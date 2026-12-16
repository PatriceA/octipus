//! Reading registries: the marketplace and `plugins.registries` (remote.ts,
//! marketplace.ts), listing pins (listing-pins.ts), the rollback guard
//! (registry-state.ts), listing images (marketplace-assets.ts), updates
//! (marketplace-updates.ts) and registry installs (registry-install.ts).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use octipus_plugins::marketplace::index::{
    IndexFormatError, index_signature_url, parse_index_document,
};
use octipus_plugins::marketplace::keys::{index_signature_shortfall, verify_index};
use octipus_plugins::marketplace::permissions::{
    ask_summary, diff_permissions, permissions_guidance,
};
use octipus_plugins::marketplace::{
    self as mp, IndexEntry, MARKETPLACE_OFF_MESSAGE, MARKETPLACE_PUBLISHER, MARKETPLACE_REGISTRY,
    MARKETPLACE_UNCONFIGURED_MESSAGE, MarketplaceSettings, ParsedIndex, compatibility,
    fold_for_search, newest_installable, origin_source,
};
use octipus_plugins::remote::{GuardedFetch, download_https, download_package_from};
use octipus_plugins::service::{
    InstallOptions, PluginPackageError, compare_versions, source_class,
};
use octipus_plugins::signing::{package_permissions, sha256_hex};
use octipus_plugins::trust::{SignatureCheck, TrustedPublisher};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::trust::{
    Ctx, FETCH_TIMEOUT, MAX_SIGNATURE_BYTES, Res, RevSource, RevocationInput, SYSTEM_USER_ID,
    apply_new_revocations, audit, catch_up_revocations, is_404, lock, notify_admins,
    record_revocations, revoked_now, revoked_versions, signing_keys,
};

const MAX_INDEX_BYTES: u64 = 1024 * 1024;
const REGISTRY_CACHE: Duration = Duration::from_mins(1);
const CONCURRENCY: usize = 4;
const MAX_FUTURE_SKEW_MS: i64 = 24 * 60 * 60 * 1000;
const STALE_AFTER_MS: i64 = 7 * 24 * 60 * 60_000;
const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STATS_BYTES: u64 = 256 * 1024;
const ASSET_CACHE: Duration = Duration::from_hours(1);
const ASSET_CACHE_MAX_ENTRIES: usize = 64;
const ASSET_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const STATS_CACHE: Duration = Duration::from_mins(10);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn bad(e: impl std::fmt::Display) -> PluginPackageError {
    PluginPackageError::new("internal", e.to_string())
}

/// `getAppVersion`: the `version` of the install's package.json, else `0.0.0`.
pub(crate) fn app_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        crate::routes::voice::speech::octipus_root()
            .and_then(|d| std::fs::read_to_string(d.join("package.json")).ok())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("version")?.as_str().map(str::to_owned))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "0.0.0".to_owned())
    })
}

/// A registry to read (`RegistrySource`).
#[derive(Debug, Clone)]
pub(crate) struct Source {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) publisher: Option<String>,
    /// The marketplace's signing keys (instead of `plugins.trustedPublishers`).
    pub(crate) publishers: Option<Vec<TrustedPublisher>>,
    pub(crate) strict: bool,
    pub(crate) marketplace: bool,
}

/// `PinMismatch`.
#[derive(Debug, Clone)]
pub(crate) struct PinMismatch {
    name: String,
    version: String,
    pinned: String,
    listed: String,
    pinned_by: Option<String>,
}

impl PinMismatch {
    fn json(&self) -> Value {
        json!({ "name": self.name, "version": self.version, "pinned": self.pinned, "listed": self.listed, "pinnedBy": self.pinned_by })
    }

    fn line(&self) -> String {
        format!(
            "{} {}: replaced: refused (pinned {}, now listed as {})",
            self.name, self.version, self.pinned, self.listed
        )
    }
}

/// `FetchedIndex`.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub(crate) index: ParsedIndex,
    signed_by: Option<String>,
    replaced: Vec<PinMismatch>,
}

/// `IndexResult`.
#[derive(Debug, Clone)]
pub(crate) struct IndexResult {
    pub(crate) fetched: Option<Arc<Fetched>>,
    pub(crate) error: Option<String>,
}

impl IndexResult {
    fn entries(&self) -> &[IndexEntry] {
        self.fetched.as_ref().map_or(&[], |f| &f.index.entries)
    }
}

type Cache = HashMap<String, (Instant, IndexResult)>;
static INDEXES: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

/// `clearRegistryCache`.
pub(crate) fn clear_registry_cache() {
    lock(&INDEXES).clear();
}

/// `configuredRegistries`: `plugins.registries` without "marketplace" or a name used twice.
pub(crate) fn configured_registries(ctx: &Ctx) -> Vec<Source> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in &ctx.p.registries {
        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(url) = r.get("url").and_then(Value::as_str) else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("marketplace") || !seen.insert(name.to_owned()) {
            tracing::warn!(
                registry = name,
                "A registry named \"marketplace\", or a registry name used twice, is ignored"
            );
            continue;
        }
        out.push(Source {
            name: name.to_owned(),
            url: url.to_owned(),
            publisher: r
                .get("publisher")
                .and_then(Value::as_str)
                .map(str::to_owned),
            publishers: None,
            strict: false,
            marketplace: false,
        });
    }
    out
}

/// `marketplaceSource`.
pub(crate) async fn marketplace_source(ctx: &Ctx) -> Res<Result<Source, String>> {
    let url = match &ctx.p.marketplace {
        MarketplaceSettings::Off => return Ok(Err(MARKETPLACE_OFF_MESSAGE.into())),
        MarketplaceSettings::Unconfigured { .. } => {
            return Ok(Err(MARKETPLACE_UNCONFIGURED_MESSAGE.into()));
        }
        MarketplaceSettings::Ready { url, .. } => url.clone(),
    };
    let keys = match signing_keys(ctx).await? {
        Ok(k) => k,
        Err(e) => return Ok(Err(format!("The Octipus marketplace is unavailable: {e}"))),
    };
    if keys.publishers.is_empty() {
        return Ok(Err("The Octipus marketplace is unavailable: its keys.json endorses no signing key that is trusted now".into()));
    }
    Ok(Ok(Source {
        name: MARKETPLACE_REGISTRY.into(),
        url,
        publisher: Some(MARKETPLACE_PUBLISHER.into()),
        publishers: Some(keys.publishers),
        strict: true,
        marketplace: true,
    }))
}

/// `sourceByName`.
pub(crate) async fn source_by_name(ctx: &Ctx, name: &str) -> Res<Result<Source, String>> {
    if name == MARKETPLACE_REGISTRY {
        return marketplace_source(ctx).await;
    }
    Ok(configured_registries(ctx)
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| format!("No registry named \"{name}\" in plugins.registries")))
}

/// The marketplace source when it is ready and trusted, then every configured registry.
async fn all_sources(ctx: &Ctx) -> Res<(Vec<Source>, Option<String>)> {
    let mut out = Vec::new();
    let mut error = None;
    if matches!(ctx.p.marketplace, MarketplaceSettings::Ready { .. }) {
        match marketplace_source(ctx).await? {
            Ok(s) => out.push(s),
            Err(e) => error = Some(e),
        }
    }
    out.extend(configured_registries(ctx));
    Ok((out, error))
}

/// `readIndex` of every source, four at a time.
// ponytail: batches of four (Node's mapBounded keeps four in flight).
async fn read_all(ctx: &Ctx, sources: &[Source]) -> Res<Vec<IndexResult>> {
    let mut out = Vec::with_capacity(sources.len());
    for chunk in sources.chunks(CONCURRENCY) {
        let reads: Vec<_> = chunk.iter().map(|s| Box::pin(read_index(ctx, s))).collect();
        for r in futures_util::future::join_all(reads).await {
            out.push(r?);
        }
    }
    Ok(out)
}

/// `revokedKeysNow(registry)`.
async fn revoked_keys_for(ctx: &Ctx, src: &Source) -> Res<Vec<String>> {
    if src.marketplace {
        return revoked_now(&ctx.db, &ctx.p).await;
    }
    let mut seen = HashSet::new();
    Ok(ctx
        .p
        .revoked_keys
        .iter()
        .filter(|k| seen.insert(*k))
        .cloned()
        .collect())
}

/// `readIndex`: the index, cached 60 s per registry and trust; a refusal is the error.
pub(crate) async fn read_index(ctx: &Ctx, src: &Source) -> Res<IndexResult> {
    let trust = if src.publisher.is_none() {
        String::new()
    } else {
        let own = src
            .publishers
            .as_ref()
            .map(|ps| ps.iter().map(|p| p.public_key.as_str()).collect::<Vec<_>>());
        format!(
            "{}{}",
            ctx.p.fingerprint(),
            sha256_hex(json!(own).to_string().as_bytes())
        )
    };
    let key = format!(
        "{}\n{}\n{}\n{trust}",
        src.name,
        src.url,
        src.publisher.as_deref().unwrap_or("")
    );
    {
        let mut cache = lock(&INDEXES);
        if let Some((at, r)) = cache.get(&key)
            && at.elapsed() < REGISTRY_CACHE
        {
            return Ok(r.clone());
        }
        cache.retain(|_, (at, _)| at.elapsed() < REGISTRY_CACHE);
    }
    let result = match fetch_index(ctx, src).await? {
        Ok(f) => {
            let error = (f.index.entries.is_empty() && !f.index.problems.is_empty())
                .then(|| f.index.problems[0].clone());
            IndexResult {
                fetched: Some(Arc::new(f)),
                error,
            }
        }
        Err(e) => {
            tracing::warn!(registry = src.name, err = %e, "Plugin registry could not be read");
            IndexResult {
                fetched: None,
                error: Some(e),
            }
        }
    };
    lock(&INDEXES).insert(key, (Instant::now(), result.clone()));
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

/// `fetchRegistryIndex`: download, signature, schema, expiry, pins, rollback guard, revocations.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
async fn fetch_index(ctx: &Ctx, src: &Source) -> Res<Result<Fetched, String>> {
    let sig_url = match &src.publisher {
        None => None,
        Some(_) => Some(refuse!(index_signature_url(&src.url))),
    };
    let body = refuse!(
        download_https(
            &GuardedFetch,
            &src.url,
            MAX_INDEX_BYTES,
            FETCH_TIMEOUT,
            false
        )
        .await
    );
    let signed_by = match (&sig_url, &src.publisher) {
        (Some(sig_url), Some(publisher)) => {
            let text = match download_https(
                &GuardedFetch,
                sig_url,
                MAX_SIGNATURE_BYTES,
                FETCH_TIMEOUT,
                false,
            )
            .await
            {
                Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                Err(e) if is_404(&e) => None,
                Err(e) => return Ok(Err(format!("The index signature could not be read: {e}"))),
            };
            let publishers = src.publishers.as_ref().unwrap_or(&ctx.p.trusted);
            let revoked = revoked_keys_for(ctx, src).await?;
            match verify_index(&body, text.as_deref(), publisher, publishers, &revoked) {
                SignatureCheck::Valid { key_id, .. } => Some(key_id),
                check => {
                    return Ok(Err(index_signature_shortfall(
                        publisher,
                        src.publishers.is_some(),
                        sig_url,
                        &check,
                    )));
                }
            }
        }
        _ => None,
    };
    let Ok(json) = serde_json::from_slice::<Value>(&body) else {
        return Ok(Err("The index is not valid JSON".into()));
    };
    let mut index = refuse!(
        parse_index_document(&json, (&src.name, &src.url), src.strict, src.strict)
            .map_err(|IndexFormatError(m)| m)
    );
    if src.strict && index.schema != 2 {
        return Ok(Err("This registry requires index v2 (schema 2)".into()));
    }
    if let Some(exp) = index.expires
        && exp <= now_ms()
    {
        return Ok(Err(format!(
            "The index expired at {}; refused (the registry must publish a fresh one)",
            mp::iso(exp)
        )));
    }
    let sha = format!("sha256:{}", sha256_hex(&body));
    // The marketplace's distrust hook: its index must be signed; key revocations live in keys.json.
    if src.marketplace {
        if signed_by.is_none() {
            return Ok(Err("The marketplace index is not signed".into()));
        }
        if !index.revoked.keys.is_empty() {
            tracing::info!(
                count = index.revoked.keys.len(),
                "plugin marketplace: key revocations in the index are ignored (they live in keys.json)"
            );
        }
    }
    let revoked = revoked_keys_for(ctx, src).await?;
    let (changed, dropped) = check_pins(
        &ctx.db,
        &src.url,
        &index.entries,
        &revoked.iter().cloned().collect(),
    )
    .await?;
    if !dropped.is_empty() {
        tracing::warn!(
            registry = src.name,
            "Listing pins taken under a revoked key were dropped"
        );
        audit(&ctx.db, SYSTEM_USER_ID, "settings_changed", &src.name, json!({
            "op": "listing_pins_dropped", "registry": src.name, "url": src.url, "dropped": dropped.iter().take(100).collect::<Vec<_>>(),
        }))
        .await;
    }
    if let (Some(by), Some(at)) = (&signed_by, index.generated_at) {
        refuse!(accept_index_time(&ctx.db, &src.url, at, &sha, by, &revoked).await?);
    }
    if !changed.is_empty() {
        let refused: HashSet<String> = changed
            .iter()
            .map(|c| format!("{}@{}", c.name, c.version))
            .collect();
        index
            .entries
            .retain(|e| !refused.contains(&format!("{}@{}", e.name, e.version)));
        index.problems.extend(changed.iter().map(PinMismatch::line));
        report_changed(&ctx.db, src, &changed).await;
    }
    pin_listings(&ctx.db, &src.url, &index.entries, signed_by.as_deref()).await?;
    if index.schema == 2
        && src.publishers.is_none()
        && (!index.revoked.packages.is_empty() || !index.revoked.keys.is_empty())
    {
        tracing::info!(
            registry = src.name,
            "A registry index lists revocations; only the marketplace's are applied"
        );
    }
    if src.marketplace
        && let (Some(at), Some(by), MarketplaceSettings::Ready { url, .. }) =
            (index.generated_at, &signed_by, &ctx.p.marketplace)
    {
        let items: Vec<RevocationInput> = index
            .revoked
            .packages
            .iter()
            .map(|(n, v, r)| RevocationInput::Package {
                name: n.clone(),
                version: v.clone(),
                reason: r.clone(),
            })
            .collect();
        let added = record_revocations(
            &ctx.db,
            &ctx.p,
            &items,
            &RevSource {
                registry_url: url,
                signed_by_key: by,
                generated_at: at,
            },
        )
        .await?;
        apply_new_revocations(ctx, &added).await?;
        catch_up_revocations(ctx).await?;
    }
    if !index.problems.is_empty() {
        tracing::warn!(registry = src.name, problems = ?index.problems.iter().take(20).collect::<Vec<_>>(), "Plugin registry index has entries that were skipped");
    }
    Ok(Ok(Fetched {
        index,
        signed_by,
        replaced: changed,
    }))
}

/// `reportChangedListings`: once per registry and change, audited, admins told.
async fn report_changed(db: &PgPool, src: &Source, changed: &[PinMismatch]) {
    static REPORTED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let list = changed
        .iter()
        .map(|c| {
            format!(
                "{} {} (pinned {}, now listed as {})",
                c.name, c.version, c.pinned, c.listed
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    {
        let mut seen = lock(&REPORTED);
        if seen.len() > 500 {
            seen.clear();
        }
        if !seen.insert(format!("{}\n{list}", src.url)) {
            return;
        }
    }
    let changed_json: Vec<Value> = changed.iter().map(PinMismatch::json).collect();
    tracing::error!(
        registry = src.name,
        "A plugin registry index lists other content for versions already published; those entries are refused"
    );
    audit(
        db,
        SYSTEM_USER_ID,
        "permission_denied",
        &src.name,
        json!({
            "op": "listing_replaced", "registry": src.name, "url": src.url, "changed": changed_json,
        }),
    )
    .await;
    let what = if changed.len() == 1 {
        "a version".to_owned()
    } else {
        format!("{} versions", changed.len())
    };
    notify_admins(db, "plugin_listing_replaced", &format!("Plugin registry {} changed a published version", src.name),
        &format!("The index of {} lists other content for {what} it published before: {list}. Those entries are refused (replaced: refused); the rest of the index is listed. If the change is legitimate, reset the pin (DELETE /api/plugin-packages/pins, with a reason).", src.name),
        json!({ "registry": src.name, "changed": changed_json })).await;
}

// ── Listing pins and the rollback guard ─────────────────────────────────────

/// `checkPins`: versions listed with other content than first pinned, and the
/// pins dropped because the key that took them is revoked.
pub(super) async fn check_pins(
    db: &PgPool,
    url: &str,
    entries: &[IndexEntry],
    revoked: &HashSet<String>,
) -> Res<(Vec<PinMismatch>, Vec<Value>)> {
    let hashed: Vec<&IndexEntry> = entries
        .iter()
        .filter(|e| e.content_hash.is_some())
        .collect();
    if hashed.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let names: Vec<String> = hashed
        .iter()
        .map(|e| e.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let pins: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT name, version, content_hash, signed_by FROM plugin_listing_pins WHERE registry_url = $1 AND name = ANY($2)",
    )
    .bind(url)
    .bind(&names)
    .fetch_all(db)
    .await?;
    let dropped: Vec<&(String, String, String, Option<String>)> = pins
        .iter()
        .filter(|p| p.3.as_ref().is_some_and(|s| revoked.contains(s)))
        .collect();
    let mut by_signer: HashMap<&str, HashSet<&str>> = HashMap::new();
    for d in &dropped {
        by_signer
            .entry(d.3.as_deref().unwrap_or(""))
            .or_default()
            .insert(&d.0);
    }
    for (signer, names) in by_signer {
        sqlx::query("DELETE FROM plugin_listing_pins WHERE registry_url = $1 AND signed_by = $2 AND name = ANY($3)")
            .bind(url)
            .bind(signer)
            .bind(names.into_iter().collect::<Vec<_>>())
            .execute(db)
            .await?;
    }
    let gone: HashSet<String> = dropped.iter().map(|d| format!("{}@{}", d.0, d.1)).collect();
    let pinned: HashMap<String, &(String, String, String, Option<String>)> = pins
        .iter()
        .map(|p| (format!("{}@{}", p.0, p.1), p))
        .filter(|(k, _)| !gone.contains(k))
        .collect();
    let changed = hashed
        .iter()
        .filter_map(|e| {
            let pin = pinned.get(&format!("{}@{}", e.name, e.version))?;
            let listed = e.content_hash.as_ref()?;
            (&pin.2 != listed).then(|| PinMismatch {
                name: e.name.clone(),
                version: e.version.clone(),
                pinned: pin.2.clone(),
                listed: listed.clone(),
                pinned_by: pin.3.clone(),
            })
        })
        .collect();
    let dropped = dropped
        .iter()
        .map(|d| json!({ "name": d.0, "version": d.1, "contentHash": d.2, "signedBy": d.3 }))
        .collect();
    Ok((changed, dropped))
}

/// `pinListings`: pin each hashed version not pinned yet.
pub(super) async fn pin_listings(
    db: &PgPool,
    url: &str,
    entries: &[IndexEntry],
    signed_by: Option<&str>,
) -> Res<()> {
    let hashed: Vec<&IndexEntry> = entries
        .iter()
        .filter(|e| e.content_hash.is_some())
        .collect();
    if hashed.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO plugin_listing_pins (registry_url, name, version, content_hash, signed_by)
         SELECT $1, n, v, h, $5 FROM unnest($2::text[], $3::text[], $4::text[]) AS x(n, v, h)
         ON CONFLICT DO NOTHING",
    )
    .bind(url)
    .bind(hashed.iter().map(|e| e.name.as_str()).collect::<Vec<_>>())
    .bind(
        hashed
            .iter()
            .map(|e| e.version.as_str())
            .collect::<Vec<_>>(),
    )
    .bind(
        hashed
            .iter()
            .filter_map(|e| e.content_hash.as_deref())
            .collect::<Vec<_>>(),
    )
    .bind(signed_by)
    .execute(db)
    .await?;
    Ok(())
}

/// `resetPin` (audited): the pin's content hash, if there was one.
pub(crate) async fn reset_pin(
    db: &PgPool,
    url: &str,
    name: &str,
    version: &str,
    actor: &str,
    reason: &str,
) -> Res<Option<String>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "DELETE FROM plugin_listing_pins WHERE registry_url = $1 AND name = $2 AND version = $3 RETURNING content_hash, signed_by",
    )
    .bind(url)
    .bind(name)
    .bind(version)
    .fetch_optional(db)
    .await?;
    let Some((hash, signed_by)) = row else {
        return Ok(None);
    };
    let reason: String = reason.chars().take(500).collect();
    audit(db, actor, "settings_changed", name, json!({
        "op": "listing_pin_reset", "registryUrl": url, "name": name, "version": version, "contentHash": hash, "signedBy": signed_by, "reason": reason,
    }))
    .await;
    Ok(Some(hash))
}

/// `acceptIndexTime`: refuse an index older than (or as old as, with other
/// content) the last one accepted, unless that one's key is distrusted now.
pub(super) async fn accept_index_time(
    db: &PgPool,
    url: &str,
    generated: i64,
    sha: &str,
    signed_by: &str,
    distrusted: &[String],
) -> Res<Result<(), String>> {
    if generated > now_ms() + MAX_FUTURE_SKEW_MS {
        return Ok(Err(format!(
            "The index is dated {}, more than a day ahead of this host's clock; refused",
            mp::iso(generated)
        )));
    }
    #[allow(clippy::cast_precision_loss)] // ms timestamps are far below 2^53
    let at = generated as f64;
    let accepted: Option<String> = sqlx::query_scalar(
        "INSERT INTO plugin_registry_state AS t (registry_url, last_generated_at, last_index_sha256, last_signed_by, updated_at)
         VALUES ($1, to_timestamp($2::float8 / 1000), $3, $4, now())
         ON CONFLICT (registry_url) DO UPDATE SET last_generated_at = EXCLUDED.last_generated_at,
           last_index_sha256 = EXCLUDED.last_index_sha256, last_signed_by = EXCLUDED.last_signed_by, updated_at = EXCLUDED.updated_at
         WHERE t.last_generated_at < EXCLUDED.last_generated_at
           OR (t.last_generated_at = EXCLUDED.last_generated_at AND t.last_index_sha256 = EXCLUDED.last_index_sha256)
           OR t.last_signed_by = ANY($5)
         RETURNING registry_url",
    )
    .bind(url)
    .bind(at)
    .bind(sha)
    .bind(signed_by)
    .bind(distrusted)
    .fetch_optional(db)
    .await?;
    if accepted.is_some() {
        return Ok(Ok(()));
    }
    let last = last_index_time(db, url).await?;
    let last_at = last.map_or_else(|| "unknown".to_owned(), mp::iso);
    Ok(Err(if last == Some(generated) {
        format!(
            "The index has the same generatedAt ({last_at}) as the last one accepted, but different content; refused"
        )
    } else {
        format!(
            "The index was generated at {}, before the last one accepted from this registry ({last_at}): an older index is never accepted again (a rollback); refused",
            mp::iso(generated)
        )
    }))
}

/// `lastIndexTime` (ms).
async fn last_index_time(db: &PgPool, url: &str) -> Res<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT (extract(epoch FROM last_generated_at) * 1000)::int8 FROM plugin_registry_state WHERE registry_url = $1",
    )
    .bind(url)
    .fetch_optional(db)
    .await?)
}

// ── GET /registry ───────────────────────────────────────────────────────────

/// `name` → installed version.
async fn installed_versions(db: &PgPool) -> Res<HashMap<String, (String, Option<Value>)>> {
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT name, version, origin::text FROM plugin_packages")
            .fetch_all(db)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(n, v, o)| (n, (v, o.and_then(|o| serde_json::from_str(&o).ok()))))
        .collect())
}

/// `listRegistry`: what `plugins.registries` list, with the version installed here.
pub(crate) async fn list_registry(ctx: &Ctx) -> Res<Value> {
    let sources = configured_registries(ctx);
    let results = read_all(ctx, &sources).await?;
    let installed = installed_versions(&ctx.db).await?;
    let packages: Vec<Value> = results
        .iter()
        .flat_map(IndexResult::entries)
        .map(|e| e.v1_view(installed.get(&e.name).map(|i| i.0.as_str())))
        .collect();
    let errors: Vec<Value> = sources
        .iter()
        .zip(&results)
        .filter_map(|(s, r)| {
            r.error
                .as_ref()
                .map(|e| json!({ "registry": s.name, "error": e }))
        })
        .collect();
    Ok(json!({ "packages": packages, "errors": errors }))
}

// ── GET /marketplace ────────────────────────────────────────────────────────

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    use std::fmt::Write as _;
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

/// `assetProxyUrl`.
fn asset_proxy_url(url: &str) -> String {
    format!(
        "/api/plugin-packages/marketplace/asset?url={}",
        encode_uri_component(url)
    )
}

fn compat_json((ok, reason): (bool, Option<String>)) -> Value {
    json!({ "ok": ok, "reason": reason })
}

fn warning(code: &str, message: impl Into<String>) -> Value {
    json!({ "code": code, "message": message.into() })
}

fn runtime_of(e: &IndexEntry) -> Option<&str> {
    e.permissions.as_ref()?.get("runtime")?.as_str()
}

/// `pluginView`: one card of a registry's versions of a package.
#[allow(clippy::too_many_lines)] // one card, field by field
fn plugin_view(
    ctx: &Ctx,
    entries: &[&IndexEntry],
    installed: Option<&(String, Option<Value>)>,
    revoked_in_force: &HashMap<String, String>,
    downloads: Option<u64>,
    app: &str,
) -> Value {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| compare_versions(&b.version, &a.version));
    let newest = sorted[0];
    let none = HashMap::new();
    let revoked = if newest.registry == MARKETPLACE_REGISTRY {
        revoked_in_force
    } else {
        &none
    };
    let latest = newest_installable(&sorted, revoked, app);
    let shown = latest.unwrap_or(newest);
    let registry = &newest.registry;
    let key = |e: &IndexEntry, v: &str| format!("{}@{v}", e.name);
    let versions: Vec<Value> = sorted
        .iter()
        .map(|e| json!({
            "version": e.version, "publishedAt": e.published_at, "sha256": e.sha256, "contentHash": e.content_hash,
            "apiVersion": e.api_version, "minOctipus": e.min_octipus, "compatibility": compat_json(compatibility(e, app)),
            "revoked": revoked.get(&key(e, &e.version)),
        }))
        .collect();
    let text =
        |pick: fn(&IndexEntry) -> Option<&String>| sorted.iter().find_map(|e| pick(e).cloned());
    let source = origin_source(registry);
    let installed_source = installed.and_then(|i| i.1.as_ref()?.get("source")?.as_str());
    let same_source = installed.is_some() && installed_source == Some(source.as_str());
    let update_available = match (installed, latest) {
        (Some(i), Some(l)) if same_source && compare_versions(&l.version, &i.0).is_gt() => {
            Some(l.version.clone())
        }
        _ => None,
    };
    let installed_revoked = installed
        .filter(|_| installed_source == Some("marketplace"))
        .and_then(|i| revoked.get(&key(newest, &i.0)).cloned());
    let all_revoked = sorted
        .iter()
        .all(|e| revoked.contains_key(&key(e, &e.version)))
        .then(|| revoked.get(&key(newest, &newest.version)).cloned())
        .flatten();
    let origin = json!({ "source": source });
    let refused = ctx.svc.sandbox_refused(&origin);
    let mut warnings = Vec::new();
    if let Some(r) = refused.filter(|_| !matches!(runtime_of(shown), Some("in-process" | "wasm"))) {
        warnings.push(warning("sandbox_unavailable", r));
    }
    match &shown.permissions {
        Some(p) => warnings.extend(permissions_guidance(p)),
        None => warnings.push(warning("no_permissions_listed", "This registry does not list what the package asks for (index v1); read its manifest after installing, before enabling it.")),
    }
    if let Some(d) = &newest.deprecated {
        warnings.push(warning("deprecated", format!("Deprecated: {d}")));
    }
    if installed.is_some() && !same_source {
        warnings.push(warning("source_change", format!(
            "The installed version came from {}; installing this one changes its source (you will be asked to confirm).",
            installed_source.unwrap_or("an install made before provenance was recorded")
        )));
    }
    if let Some(r) = &installed_revoked {
        warnings.push(warning(
            "installed_revoked",
            format!("The installed version is revoked: {r}"),
        ));
    }
    let compat = if latest.is_some() {
        compat_json((true, None))
    } else if compatibility(newest, app).0 {
        compat_json((
            false,
            Some("No version can be installed here (revoked or deprecated)".into()),
        ))
    } else {
        compat_json(compatibility(newest, app))
    };
    json!({
        "registry": registry,
        "name": newest.name,
        "title": shown.title.clone().unwrap_or_else(|| newest.name.clone()),
        "summary": shown.summary.clone().unwrap_or_default(),
        "description": shown.description.clone().unwrap_or_default(),
        "category": shown.category,
        "tags": shown.tags,
        "author": shown.author,
        "homepage": shown.homepage,
        "license": shown.license,
        "publisher": shown.publisher,
        "icon": shown.icon.as_deref().map(asset_proxy_url),
        "screenshots": shown.screenshots.iter().map(|s| asset_proxy_url(s)).collect::<Vec<_>>(),
        "readme": text(|e| e.readme.as_ref()),
        "changelog": text(|e| e.changelog.as_ref()),
        "latest": latest.map(|l| &l.version),
        "versions": versions,
        "permissions": shown.permissions,
        "askSummary": shown.permissions.as_ref().map(ask_summary).unwrap_or_default(),
        "declarations": shown.permissions.as_ref().map(|p| ctx.svc.listing_items(p, &origin)).unwrap_or_default(),
        "warnings": warnings,
        "compatibility": compat,
        "installedVersion": installed.map(|i| &i.0),
        "installedOrigin": installed.and_then(|i| i.1.clone()),
        "updateAvailable": update_available,
        "revoked": installed_revoked.or(all_revoked),
        "deprecated": newest.deprecated,
        "downloads": downloads,
    })
}

fn matches(p: &Value, q: Option<&str>, category: Option<&str>) -> bool {
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
    if let Some(c) = category.filter(|c| !c.is_empty())
        && fold_for_search(s("category")) != fold_for_search(c)
    {
        return false;
    }
    let Some(q) = q.filter(|q| !q.trim().is_empty()) else {
        return true;
    };
    let tags: Vec<&str> = p["tags"]
        .as_array()
        .map(|t| t.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let author = p["author"]
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut fields = vec![
        s("name"),
        s("title"),
        s("summary"),
        s("description"),
        s("category"),
    ];
    fields.extend(tags);
    fields.extend([author, s("publisher")]);
    let hay = fold_for_search(&fields.join("\n"));
    fold_for_search(q)
        .split_whitespace()
        .all(|w| hay.contains(w))
}

/// `marketplaceListing`: the marketplace and the configured registries, one card per plugin.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
pub(crate) async fn marketplace_listing(
    ctx: &Ctx,
    q: Option<&str>,
    category: Option<&str>,
) -> Res<Value> {
    let mut errors: Vec<Value> = Vec::new();
    let (mut state, mut message) = match &ctx.p.marketplace {
        MarketplaceSettings::Off => ("off", Some(MARKETPLACE_OFF_MESSAGE.to_owned())),
        MarketplaceSettings::Unconfigured { .. } => (
            "unconfigured",
            Some(MARKETPLACE_UNCONFIGURED_MESSAGE.to_owned()),
        ),
        MarketplaceSettings::Ready { .. } => ("ready", None),
    };
    let (sources, source_error) = all_sources(ctx).await?;
    if let Some(e) = source_error {
        state = "error";
        message = Some(e.clone());
        errors.push(json!({ "registry": MARKETPLACE_REGISTRY, "error": e }));
    }
    let results = read_all(ctx, &sources).await?;
    let mut generated_at = None;
    let mut entries: Vec<&IndexEntry> = Vec::new();
    for (src, result) in sources.iter().zip(&results) {
        let name = if src.marketplace {
            MARKETPLACE_REGISTRY
        } else {
            src.name.as_str()
        };
        if let Some(f) = &result.fetched {
            entries.extend(&f.index.entries);
            errors.extend(
                f.replaced
                    .iter()
                    .map(|c| json!({ "registry": name, "error": c.line() })),
            );
            if src.marketplace {
                generated_at = f.index.generated_at.map(mp::iso);
            }
        } else if src.marketplace {
            state = "error";
            message = Some(format!(
                "The Octipus marketplace could not be read: {}",
                result.error.as_deref().unwrap_or("unknown error")
            ));
        }
        let only_replaced = result
            .fetched
            .as_ref()
            .is_some_and(|f| !f.replaced.is_empty() && f.index.entries.is_empty());
        if let Some(e) = result.error.as_ref().filter(|_| !only_replaced) {
            errors.push(json!({ "registry": name, "error": e }));
        }
    }
    let stale_files = match &ctx.p.marketplace {
        MarketplaceSettings::Ready { url, .. } => {
            marketplace_freshness(&ctx.db, url, now_ms()).await?
        }
        _ => Vec::new(),
    };
    notify_stale(&ctx.db, &stale_files).await?;
    let installed = installed_versions(&ctx.db).await?;
    let revoked = revoked_versions(&ctx.db, &ctx.p).await?;
    let mp_url = sources
        .iter()
        .find(|s| s.marketplace)
        .map(|s| s.url.clone());
    let downloads = match &mp_url {
        Some(u) => marketplace_downloads(u).await,
        None => None,
    };
    let mut groups: Vec<(String, Vec<&IndexEntry>)> = Vec::new();
    for e in entries {
        let k = format!("{}\n{}", e.registry, e.name);
        match groups.iter_mut().find(|g| g.0 == k) {
            Some(g) => g.1.push(e),
            None => groups.push((k, vec![e])),
        }
    }
    let app = app_version();
    let mut plugins: Vec<Value> = groups
        .iter()
        .map(|(_, g)| {
            let first = g[0];
            let dl = (first.registry == MARKETPLACE_REGISTRY)
                .then(|| downloads.as_ref()?.get(&first.name).copied())
                .flatten();
            plugin_view(ctx, g, installed.get(&first.name), &revoked, dl, app)
        })
        .collect();
    let reg = |p: &Value| p["registry"].as_str().unwrap_or("").to_owned();
    plugins.sort_by(|a, b| {
        let (ra, rb) = (reg(a), reg(b));
        if ra == rb {
            // ponytail: code-point order; Node's localeCompare folds case and accents.
            a["title"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["title"].as_str().unwrap_or("").to_lowercase())
        } else if ra == MARKETPLACE_REGISTRY {
            std::cmp::Ordering::Less
        } else if rb == MARKETPLACE_REGISTRY {
            std::cmp::Ordering::Greater
        } else {
            ra.cmp(&rb)
        }
    });
    let mut categories: Vec<String> = plugins
        .iter()
        .filter_map(|p| p["category"].as_str().map(str::to_owned))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    categories.sort();
    let plugins: Vec<Value> = plugins
        .into_iter()
        .filter(|p| matches(p, q, category))
        .collect();
    Ok(
        json!({ "state": state, "message": message, "generatedAt": generated_at, "plugins": plugins, "categories": categories, "errors": errors, "stale": stale_files }),
    )
}

/// `marketplaceFreshness`: keys.json or index accepted more than 7 days ago.
async fn marketplace_freshness(db: &PgPool, url: &str, now: i64) -> Res<Vec<Value>> {
    let keys: Option<i64> = sqlx::query_scalar(
        "SELECT (extract(epoch FROM generated_at) * 1000)::int8 FROM plugin_marketplace_keys WHERE registry_url = $1",
    )
    .bind(url)
    .fetch_optional(db)
    .await?;
    let index = last_index_time(db, url).await?;
    let mut out = Vec::new();
    for (file, at) in [("keys.json", keys), ("index", index)] {
        let Some(at) = at.filter(|at| now - at > STALE_AFTER_MS) else {
            continue;
        };
        let days = (now - at) / 86_400_000;
        let what = if file == "index" {
            "marketplace index"
        } else {
            "marketplace keys.json"
        };
        out.push(json!({
            "file": file, "generatedAt": mp::iso(at),
            "message": format!("The last {what} accepted here was generated {days} days ago ({}). Revocations published since may not have reached this host: check that it can reach the marketplace, and that the marketplace still publishes.", mp::iso(at)),
        }));
    }
    Ok(out)
}

/// `notifyStale`: once per stale file and date.
async fn notify_stale(db: &PgPool, stale: &[Value]) -> Res<()> {
    for s in stale {
        let (file, at) = (
            s["file"].as_str().unwrap_or(""),
            s["generatedAt"].as_str().unwrap_or(""),
        );
        let fresh: Option<String> = sqlx::query_scalar(
            "INSERT INTO plugin_update_notices (name, version) VALUES ($1, $2) ON CONFLICT DO NOTHING RETURNING name",
        )
        .bind(format!("marketplace:stale:{file}"))
        .bind(at)
        .fetch_optional(db)
        .await?;
        if fresh.is_some() {
            notify_admins(
                db,
                "plugin_marketplace_stale",
                &format!("Plugin marketplace: the {file} is out of date"),
                s["message"].as_str().unwrap_or(""),
                json!({ "file": file, "generatedAt": at }),
            )
            .await;
        }
    }
    Ok(())
}

/// `marketplaceDownloads`: the counts of `<origin>/stats.json`, cached 10 min; `None` without one.
async fn marketplace_downloads(index_url: &str) -> Option<HashMap<String, u64>> {
    type Stats = HashMap<String, (Instant, Option<HashMap<String, u64>>)>;
    static STATS: LazyLock<Mutex<Stats>> = LazyLock::new(Mutex::default);
    let origin = url::Url::parse(index_url).ok()?.origin();
    if !origin.is_tuple() {
        return None;
    }
    let stats_url = format!("{}/stats.json", origin.ascii_serialization());
    if let Some((at, d)) = lock(&STATS).get(&stats_url)
        && at.elapsed() < STATS_CACHE
    {
        return d.clone();
    }
    let downloads = match download_https(
        &GuardedFetch,
        &stats_url,
        MAX_STATS_BYTES,
        FETCH_TIMEOUT,
        true,
    )
    .await
    {
        Ok(bytes) => parse_stats(&bytes),
        Err(e) => {
            tracing::debug!(err = %e, "plugin marketplace: no download counts");
            None
        }
    };
    lock(&STATS).insert(stats_url, (Instant::now(), downloads.clone()));
    downloads
}

/// `statsSchema`: `{ generatedAt, downloads: { name: count } }`, nothing else.
fn parse_stats(bytes: &[u8]) -> Option<HashMap<String, u64>> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let o = v.as_object()?;
    let name_ok = |n: &str| {
        let b = n.as_bytes();
        (2..=50).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    };
    let ok = o.len() == 2
        && o.get("generatedAt")
            .and_then(Value::as_str)
            .and_then(mp::iso_time)
            .is_some()
        && o.get("downloads")
            .and_then(Value::as_object)
            .is_some_and(|d| d.len() <= 10_000);
    if !ok {
        tracing::info!("plugin marketplace: stats.json ignored (does not fit its schema)");
        return None;
    }
    let mut out = HashMap::new();
    for (k, n) in o["downloads"].as_object()? {
        let n = n.as_u64().filter(|n| *n <= 1_000_000_000_000)?;
        if !name_ok(k) {
            return None;
        }
        out.insert(k.clone(), n);
    }
    Some(out)
}

// ── GET /marketplace/asset ──────────────────────────────────────────────────

type Image = (&'static str, Arc<Vec<u8>>);
static ASSETS: LazyLock<Mutex<Vec<(String, Instant, Image)>>> = LazyLock::new(Mutex::default);

/// `fetchListingAsset`: an image a registry lists, fetched from its origin
/// (cached an hour); else the status and message (`AssetError`).
// ponytail: no in-flight dedupe; two first views of one image fetch it twice.
pub(crate) async fn fetch_listing_asset(
    ctx: &Ctx,
    url: &str,
) -> Res<Result<Image, (u16, &'static str)>> {
    if url.len() > 2000 {
        return Ok(Err((400, "Not an asset URL")));
    }
    let (sources, _) = all_sources(ctx).await?;
    let listed = read_all(ctx, &sources).await?.iter().any(|r| {
        r.entries()
            .iter()
            .any(|e| e.icon.as_deref() == Some(url) || e.screenshots.iter().any(|s| s == url))
    });
    {
        let mut cache = lock(&ASSETS);
        if !listed {
            cache.retain(|(u, ..)| u != url);
            return Ok(Err((404, "Not an image a registry lists")));
        }
        if let Some((_, at, img)) = cache.iter().find(|(u, ..)| u == url)
            && at.elapsed() < ASSET_CACHE
        {
            return Ok(Ok(img.clone()));
        }
    }
    let bytes = match download_https(&GuardedFetch, url, MAX_ASSET_BYTES, FETCH_TIMEOUT, true).await
    {
        Ok(b) => b,
        Err(e) => {
            tracing::info!(url, err = %e, "plugin marketplace: listing image not fetched");
            return Ok(Err(if e.contains("larger than") {
                (413, "The image is too large")
            } else {
                (502, "The image could not be fetched")
            }));
        }
    };
    let Some(kind) = mp::sniff_image(&bytes) else {
        return Ok(Err((415, "Not a PNG, JPEG, WebP or GIF image")));
    };
    let img: Image = (kind, Arc::new(bytes));
    let mut cache = lock(&ASSETS);
    cache.retain(|(u, ..)| u != url);
    cache.push((url.to_owned(), Instant::now(), img.clone()));
    let mut total: usize = cache.iter().map(|c| c.2.1.len()).sum();
    while cache.len() > ASSET_CACHE_MAX_ENTRIES || total > ASSET_CACHE_MAX_BYTES {
        total -= cache.remove(0).2.1.len();
    }
    Ok(Ok(img))
}

// ── GET /updates ────────────────────────────────────────────────────────────

/// `listUpdates`: installed packages with a newer installable version from the same source.
pub(crate) async fn list_updates(ctx: &Ctx) -> Res<Vec<Value>> {
    let rows = ctx.svc.installed().await?;
    let revoked = revoked_versions(&ctx.db, &ctx.p).await?;
    let none = HashMap::new();
    let app = app_version();
    let mut indexes: HashMap<String, Option<IndexResult>> = HashMap::new();
    let mut out = Vec::new();
    for row in rows {
        let source = row
            .origin
            .as_ref()
            .and_then(|o| o.get("source")?.as_str())
            .unwrap_or("");
        let registry = if source == "marketplace" {
            MARKETPLACE_REGISTRY.to_owned()
        } else if let Some(r) = source.strip_prefix("registry:") {
            r.to_owned()
        } else {
            continue;
        };
        if !indexes.contains_key(&registry) {
            let read = match source_by_name(ctx, &registry).await? {
                Ok(s) => Some(read_index(ctx, &s).await?),
                Err(_) => None,
            };
            indexes.insert(registry.clone(), read);
        }
        let listed: Vec<&IndexEntry> = indexes[&registry]
            .as_ref()
            .map(|r| r.entries().iter().filter(|e| e.name == row.name).collect())
            .unwrap_or_default();
        let rev = if registry == MARKETPLACE_REGISTRY {
            &revoked
        } else {
            &none
        };
        let Some(latest) = newest_installable(&listed, rev, app) else {
            continue;
        };
        if !compare_versions(&latest.version, &row.version).is_gt() {
            continue;
        }
        let diff = latest.permissions.as_ref().map(|lp| {
            diff_permissions(
                &package_permissions(&row.manifest, &ctx.svc.package_dir(&row.name)),
                lp,
            )
        });
        let mut warnings = Vec::new();
        match &diff {
            Some(d) if d["widened"] == Value::Bool(true) => {
                let wider: Vec<&str> = d["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| c["widens"] == Value::Bool(true))
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                warnings.push(warning("widens", format!("This version asks for more: {}", wider.join("; "))));
            }
            Some(_) => {}
            None => warnings.push(warning("no_permissions_listed", "The registry does not list what this version asks for; read its manifest after upgrading, before enabling it.")),
        }
        if let Some(p) = &latest.permissions {
            warnings.extend(permissions_guidance(p));
        }
        warnings.push(warning("consent", "Upgrading asks you to agree to what is new or changed; what is unchanged and you agreed to before carries over. It lands disabled unless you enable it after the upgrade."));
        out.push(json!({ "name": row.name, "installed": row.version, "latest": latest.version, "registry": registry, "diff": diff, "warnings": warnings }));
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(out)
}

// ── Registry installs (registry-install.ts) ─────────────────────────────────

/// `RegistryInstallRequest`.
#[allow(clippy::struct_excessive_bools)] // Node's option flags, one each
#[derive(Debug, Clone, Default)]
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

/// `ResolvedRegistryInstall`.
pub(crate) struct Resolved {
    pub(crate) entry: IndexEntry,
    pub(crate) options: InstallOptions,
    pub(crate) incompatible: Option<String>,
    pub(crate) same_origin: bool,
    pub(crate) guidance: Vec<Value>,
}

fn invalid(m: impl Into<String>) -> PluginPackageError {
    PluginPackageError::new("invalid", m)
}

/// `resolveRegistryInstall`: the listed version to install and how.
#[allow(clippy::too_many_lines)] // Node's checks, in Node's order
pub(crate) async fn resolve_registry_install(ctx: &Ctx, req: &RegistryInstall) -> Res<Resolved> {
    let src = source_by_name(ctx, &req.registry).await?.map_err(invalid)?;
    let result = read_index(ctx, &src).await?;
    let Some(fetched) = &result.fetched else {
        return Err(invalid(format!(
            "The registry {} cannot be read: {}",
            req.registry,
            result.error.as_deref().unwrap_or("unknown error")
        )));
    };
    let listed: Vec<&IndexEntry> = fetched
        .index
        .entries
        .iter()
        .filter(|e| e.name == req.name)
        .collect();
    if listed.is_empty() {
        return Err(PluginPackageError::new(
            "not_found",
            format!("{} does not list {}", req.registry, req.name),
        ));
    }
    let marketplace = req.registry == MARKETPLACE_REGISTRY;
    let revoked = if marketplace {
        revoked_versions(&ctx.db, &ctx.p).await?
    } else {
        HashMap::new()
    };
    let app = app_version();
    let at = |e: &IndexEntry| format!("{}@{}", e.name, e.version);
    let entry: &IndexEntry = if let Some(v) = &req.version {
        listed
            .iter()
            .copied()
            .find(|e| &e.version == v)
            .ok_or_else(|| {
                let all: Vec<&str> = listed.iter().map(|e| e.version.as_str()).collect();
                PluginPackageError::new(
                    "not_found",
                    format!(
                        "{} does not list {} {v} (it lists {})",
                        req.registry,
                        req.name,
                        all.join(", ")
                    ),
                )
            })?
    } else {
        let mut sorted = listed.clone();
        sorted.sort_by(|a, b| compare_versions(&b.version, &a.version));
        newest_installable(&listed, &revoked, app)
            .or_else(|| {
                sorted.into_iter().find(|e| {
                    !revoked.contains_key(&at(e))
                        && e.api_version.as_deref().is_none_or(|a| octipus_plugins::manifest::api_version_problem(a).is_none())
                })
            })
            .ok_or_else(|| invalid(format!("No version of {} in {} can be installed here (every one is revoked or written for another plugin API)", req.name, req.registry)))?
    };
    if let Some(reason) = revoked.get(&at(entry)) {
        return Err(invalid(format!(
            "{} {} is revoked by the marketplace ({reason}); not installed",
            entry.name, entry.version
        )));
    }
    let mut incompatible = None;
    if let (false, reason) = compatibility(entry, app) {
        let only_version = entry
            .min_octipus
            .as_deref()
            .is_some_and(|m| compare_versions(app, m).is_lt())
            && {
                let mut e = entry.clone();
                e.min_octipus = None;
                compatibility(&e, app).0
            };
        if !only_version {
            return Err(invalid(format!(
                "{}; not installed",
                reason.unwrap_or_default()
            )));
        }
        incompatible = Some(reason.unwrap_or_else(|| {
            format!(
                "Needs Octipus {} or newer",
                entry.min_octipus.as_deref().unwrap_or("")
            )
        }));
    }
    if src.strict && (entry.permissions.is_none() || entry.content_hash.is_none()) {
        return Err(invalid(format!(
            "The listing of {} {} states no permissions or content hash; not installed",
            entry.name, entry.version
        )));
    }
    let current = ctx.svc.find_row(&entry.name).await?;
    let origin = json!({
        "source": origin_source(&req.registry), "registry": if marketplace { "Octipus" } else { req.registry.as_str() },
        "url": entry.url, "listingVersion": entry.version, "indexGeneratedAt": fetched.index.generated_at.map(mp::iso),
    });
    let options = InstallOptions {
        upgrade: req.upgrade,
        require_trusted_signature: true,
        source: Some(entry.url.clone()),
        expect_name: Some(entry.name.clone()),
        expect_version: Some(entry.version.clone()),
        allow_signer_change: req.allow_signer_change,
        allow_downgrade: req.allow_downgrade,
        allow_source_change: req.allow_source_change,
        keep_store_data: req.keep_store_data,
        origin: Some(origin.clone()),
        require_runtime: marketplace.then(|| "package".to_owned()),
        expect_listing_hash: entry.content_hash.clone(),
        expect_listing_permissions: entry.permissions.clone(),
        trust_only: if marketplace {
            src.publishers.clone()
        } else {
            None
        },
        consent: None,
    };
    let mut guidance = match &entry.permissions {
        Some(p) => permissions_guidance(p),
        None => vec![warning(
            "no_permissions_listed",
            "This registry does not list what the package asks for (index v1); read what it declares before you agree.",
        )],
    };
    if let Some(d) = &entry.deprecated {
        guidance.push(warning("deprecated", format!("Deprecated: {d}")));
    }
    if let Some(i) = &incompatible {
        guidance.push(warning("incompatible", i.clone()));
    }
    if let Some(cur) = &current {
        let (from, to) = (
            source_class(cur.origin.as_ref()),
            source_class(Some(&origin)),
        );
        if from != to {
            guidance.push(warning(
                "source_change",
                format!("The source changed from {from} to {to} (recorded in the audit log)"),
            ));
        }
    }
    Ok(Resolved {
        entry: entry.clone(),
        options,
        incompatible,
        same_origin: src.strict,
        guidance,
    })
}

/// `installFromRegistry`: resolve, download (checked against the listed
/// sha256), install disabled; the `POST /api/plugin-packages` reply.
///
/// # Errors
/// Node's refusals; `internal` for a database failure.
pub(crate) async fn install_from_registry(
    rt: &crate::plugin_runtime::PluginRuntime,
    actor: &str,
    req: &RegistryInstall,
) -> Result<Value, PluginPackageError> {
    let ctx = Ctx::new(Arc::clone(&rt.svc)).await?;
    let resolved = resolve_registry_install(&ctx, req).await?;
    if let Some(i) = resolved
        .incompatible
        .as_ref()
        .filter(|_| !req.allow_incompatible)
    {
        return Err(PluginPackageError::new(
            "conflict",
            format!("{i}. Confirm to install it anyway (allowIncompatible: true)"),
        ));
    }
    let e = &resolved.entry;
    let download = download_package_from(
        &*rt.svc,
        &GuardedFetch,
        &e.url,
        Some(&e.sha256),
        resolved.same_origin,
    )
    .await?;
    let installed = rt
        .svc
        .install_from_directory(&download.root, actor, &resolved.options)
        .await;
    drop(download);
    let (row, warnings) = installed?;
    let mut guidance = resolved.guidance;
    guidance.push(warning("review_before_enabling", "Installed disabled: review what it declares, approve it and enable it on the Plugin packages page."));
    Ok(json!({
        "name": row.name, "version": row.version, "enabled": row.enabled, "contentHash": row.content_hash,
        "signedBy": row.signed_by, "warnings": warnings, "guidance": guidance, "origin": row.origin, "manifest": row.manifest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_component_encoding_matches_javascript() {
        assert_eq!(
            encode_uri_component("https://a.b/x y.png?q=1&r=ü"),
            "https%3A%2F%2Fa.b%2Fx%20y.png%3Fq%3D1%26r%3D%C3%BC"
        );
        assert_eq!(encode_uri_component("a-_.!~*'()"), "a-_.!~*'()");
    }

    #[test]
    fn stats_files_fit_their_schema_or_count_nothing() {
        let ok = br#"{"generatedAt":"2026-01-01T00:00:00Z","downloads":{"reader":12}}"#;
        assert_eq!(parse_stats(ok).unwrap()["reader"], 12);
        assert!(
            parse_stats(br#"{"generatedAt":"2026-01-01T00:00:00Z","downloads":{"Bad":1}}"#)
                .is_none()
        );
        assert!(
            parse_stats(br#"{"generatedAt":"2026-01-01T00:00:00Z","downloads":{},"x":1}"#)
                .is_none()
        );
        assert!(parse_stats(br#"{"generatedAt":"nope","downloads":{}}"#).is_none());
    }

    #[test]
    fn a_404_is_told_apart_from_other_statuses() {
        assert!(is_404("https://x/keys.json.sig answered HTTP 404"));
        assert!(!is_404("https://x answered HTTP 4040"));
        assert!(!is_404("https://x answered HTTP 500"));
    }
}
