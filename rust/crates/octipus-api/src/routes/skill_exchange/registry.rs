use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::{StreamExt as _, stream};
use octipus_plugins::remote::{GuardedFetch, download_https};
use octipus_plugins::service::compare_versions;
use octipus_plugins::signing::SignatureFile;
use octipus_plugins::trust::{SignatureCheck, TrustedPublisher, verify_message};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use super::{Import, MAX_BUNDLE_BYTES, Refusal, bundle, name_key, utf16_len};
use crate::AppState;
use crate::pipeline::Failure;

const INDEX_BYTES: u64 = 1024 * 1024;
const MAX_INDEXES: usize = 32;
const MAX_LISTINGS: usize = 500;
const MAX_BUNDLES: usize = 16;
const MAX_CACHED_BYTES: usize = 8 * MAX_BUNDLE_BYTES;
const MAX_REQUESTS: usize = 30;
const FETCH_WINDOW: Duration = Duration::from_mins(1);

#[derive(Clone, Deserialize)]
pub(super) struct Config {
    pub(super) name: String,
    url: String,
    #[serde(default)]
    pub(super) publishers: Vec<String>,
}

impl Config {
    fn url_key(&self) -> String {
        format!("{:x}", Sha256::digest(self.url.as_bytes()))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    name: String,
    version: String,
    description: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    author: Option<String>,
    publisher_key_id: Value,
    skills: Vec<String>,
    bundle_url: String,
    bundle_sha256: String,
    content_hash: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Request {
    registry: String,
    name: String,
    version: String,
}

pub(super) struct Source {
    pub(super) config: Config,
    request: Request,
    installed: Option<Installed>,
}

impl Source {
    pub(super) fn installed_skills(&self) -> &[String] {
        self.installed.as_ref().map_or(&[], |old| &old.skills)
    }

    pub(super) fn preview(&self) -> Value {
        json!({
            "registry": self.request.registry, "name": self.request.name,
            "version": self.request.version,
            "installed": self.installed.as_ref().map(|old| json!({"version":old.version,"contentHash":old.hash})),
        })
    }

    pub(super) fn audit(&self, details: &mut Value) {
        details["registry"] = json!(self.request.registry);
        details["listing"] = json!(self.request.name);
        details["version"] = json!(self.request.version);
    }
}

pub(super) fn request(body: &Map<String, Value>) -> Result<Option<Request>, Failure> {
    body.get("registry")
        .map(|value| {
            let invalid = || Failure::Validation("body".into());
            let request: Request = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            if [&request.registry, &request.name, &request.version]
                .into_iter()
                .all(|text| (1..=100).contains(&utf16_len(text)))
            {
                Ok(request)
            } else {
                Err(invalid())
            }
        })
        .transpose()
}

fn configured(service: &HashMap<String, Value>) -> Vec<Config> {
    service
        .get("skills.registries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .collect()
}

fn version_ok(version: &str) -> bool {
    const PATTERN: &str = r"^(?:0|[1-9][0-9]{0,5})\.(?:0|[1-9][0-9]{0,5})\.(?:0|[1-9][0-9]{0,5})(?:-(?:0|[1-9][0-9]{0,8}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9][0-9]{0,8}|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?$";
    static VERSION: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(PATTERN).ok());
    VERSION.as_ref().is_some_and(|rule| rule.is_match(version))
        && version
            .split_once('-')
            .is_none_or(|(_, pre)| pre.len() <= 64)
}

fn name_ok(name: &str) -> bool {
    let head = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    (1..=100).contains(&name.len())
        && name.bytes().next().is_some_and(head)
        && name
            .bytes()
            .all(|byte| head(byte) || matches!(byte, b'.' | b'_' | b'-'))
}

fn line(text: &str, max: usize, blank: bool) -> bool {
    (blank || !name_key(text).is_empty())
        && utf16_len(text) <= max
        && !text.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
}

fn url_ok(value: &str) -> bool {
    utf16_len(value) <= 2000
        && !value.contains('#')
        && Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.host().is_some_and(|host| match host {
                    url::Host::Domain(host) => host != "localhost" && !host.ends_with(".localhost"),
                    url::Host::Ipv4(addr) => !octipus_models::ssrf::is_private_ip(addr.into()),
                    url::Host::Ipv6(addr) => !octipus_models::ssrf::is_private_ip(addr.into()),
                })
        })
}

impl Entry {
    fn check(&self) -> Result<(), &'static str> {
        for (ok, message) in [
            (
                name_ok(&self.name),
                "name: expected lower-case letters, digits, dots, underscores or hyphens",
            ),
            (
                version_ok(&self.version),
                "version: expected a semantic version without build metadata",
            ),
            (
                line(&self.description, 1000, false),
                "description: expected one line",
            ),
            (
                self.tags.len() <= 10 && self.tags.iter().all(|tag| line(tag, 32, false)),
                "tags: expected at most ten short tags",
            ),
            (
                self.author
                    .as_ref()
                    .is_none_or(|author| line(author, 100, true)),
                "author: expected one line",
            ),
            (
                self.publisher_key_id.is_null()
                    || self
                        .publisher_key_id
                        .as_str()
                        .is_some_and(|id| bundle::is_hash(id, "ed25519:")),
                "publisherKeyId: expected an Ed25519 key id or null",
            ),
            (
                (1..=50).contains(&self.skills.len())
                    && self.skills.iter().all(|skill| line(skill, 200, false)),
                "skills: expected one to fifty skill names",
            ),
            (
                url_ok(&self.bundle_url),
                "bundleUrl: expected a public HTTPS URL",
            ),
            (
                bundle::is_hash(&self.bundle_sha256, "sha256:"),
                "bundleSha256: expected sha256:<64 lowercase hex>",
            ),
            (
                bundle::is_hash(&self.content_hash, "sha256:"),
                "contentHash: expected sha256:<64 lowercase hex>",
            ),
        ] {
            if !ok {
                return Err(message);
            }
        }
        if self
            .skills
            .iter()
            .map(|skill| name_key(skill))
            .collect::<HashSet<_>>()
            .len()
            != self.skills.len()
        {
            return Err("a skill name is listed twice");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Document {
    format: String,
    version: serde_json::Number,
    entries: Vec<Value>,
    generated_at: Option<String>,
}

struct Index {
    entries: Vec<Entry>,
    problems: Vec<String>,
}

fn parse_index(bytes: &[u8]) -> Result<Index, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "The index is not valid JSON")?;
    let doc: Document = serde_json::from_value(value).map_err(|_| "Not a valid skill index")?;
    if doc.format != "octipus-skill-index"
        || doc.version.as_f64() != Some(1.0)
        || doc.entries.len() > 2000
        || doc.generated_at.as_ref().is_some_and(|date| {
            utf16_len(date) > 40 || chrono::DateTime::parse_from_rfc3339(date).is_err()
        })
    {
        return Err("Not a valid skill index".into());
    }
    let mut problems = Vec::new();
    let mut entries = Vec::new();
    let mut counts = HashMap::new();
    for (index, record) in doc.entries.into_iter().enumerate() {
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| name_ok(name))
            .map_or_else(String::new, |name| format!(" ({name})"));
        let parsed = serde_json::from_value::<Entry>(record)
            .map_err(|_| "invalid listing")
            .and_then(|entry| entry.check().map(|()| entry));
        match parsed {
            Ok(entry) => {
                *counts
                    .entry((entry.name.clone(), entry.version.clone()))
                    .or_insert(0_u32) += 1;
                entries.push(entry);
            }
            Err(reason) => problems.push(format!("entries[{index}]{name}: {reason}")),
        }
    }
    entries.retain(|entry| {
        if counts.get(&(entry.name.clone(), entry.version.clone())) == Some(&1) {
            return true;
        }
        let note = format!(
            "{} {}: listed more than once; neither is listed",
            entry.name, entry.version
        );
        if !problems.contains(&note) {
            problems.push(note);
        }
        false
    });
    Ok(Index { entries, problems })
}

fn public_error(error: &str) -> String {
    if error.contains("took longer than") {
        "timed out".into()
    } else if error.contains("SSRF guard") {
        "it resolves to a private or reserved address (refused)".into()
    } else if error.contains("larger than") {
        format!("the file is larger than {INDEX_BYTES} bytes")
    } else if let Some((_, status)) = error.rsplit_once("answered HTTP ") {
        if status.len() == 3 && status.bytes().all(|c| c.is_ascii_digit()) {
            return format!("the server answered HTTP {status}");
        }
        "it could not be reached".into()
    } else if ["redirect", "Only https", "credentials", "Location"]
        .iter()
        .any(|part| error.contains(part))
    {
        "it redirects somewhere that is not followed".into()
    } else {
        "it could not be reached".into()
    }
}

type IndexResult = Result<Arc<Index>, String>;
type CachedIndex = Arc<AsyncMutex<Option<(Instant, IndexResult)>>>;
type IndexCache = HashMap<String, (Instant, CachedIndex)>;
static INDEXES: LazyLock<Mutex<IndexCache>> = LazyLock::new(Mutex::default);

fn index_slot(registry: &Config) -> CachedIndex {
    let key = format!("{}\n{}", registry.name, registry.url_key());
    let mut cache = INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, entry)) = cache.get(&key) {
        return entry.clone();
    }
    if cache.len() >= MAX_INDEXES
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest);
    }
    let slot = Arc::new(AsyncMutex::new(None));
    cache.insert(key, (Instant::now(), slot.clone()));
    slot
}

async fn index(registry: &Config) -> IndexResult {
    let slot = index_slot(registry);
    let mut entry = slot.lock().await;
    if let Some((expiry, result)) = &*entry
        && *expiry > Instant::now()
    {
        return result.clone();
    }
    let result = download_https(
        &GuardedFetch,
        &registry.url,
        INDEX_BYTES,
        Duration::from_secs(10),
        false,
    )
    .await
    .map_err(|error| public_error(&error))
    .and_then(|bytes| parse_index(&bytes))
    .map(Arc::new);
    let ttl = Duration::from_secs(if result.is_ok() { 300 } else { 30 });
    *entry = Some((Instant::now() + ttl, result.clone()));
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    version: String,
    content_hash: String,
}

struct Installed {
    version: String,
    hash: String,
    history: Vec<Event>,
    /// The ids of the skills it wrote.
    skills: Vec<String>,
}

type RecordKey = (String, String, String);

async fn installed_records(
    db: &PgPool,
    actor: &str,
) -> Result<HashMap<RecordKey, Installed>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT i.registry, i.registry_url_sha256, i.name, i.version, i.content_hash, i.history::text, i.skill_ids::text
         FROM skill_registry_installs i WHERE i.owner_key = $1
         AND EXISTS (SELECT 1 FROM jsonb_array_elements_text(i.skill_ids) ids(id) JOIN skills s ON s.id = ids.id)"
    ).bind(actor).fetch_all(db).await?;
    rows.into_iter()
        .map(
            |(registry, url_hash, name, version, hash, history, skills)| {
                let decode = |error| sqlx::Error::Decode(Box::new(error));
                let history = serde_json::from_str(&history).map_err(decode)?;
                let skills = serde_json::from_str(&skills).map_err(decode)?;
                Ok((
                    (registry, url_hash, name),
                    Installed {
                        version,
                        hash,
                        history,
                        skills,
                    },
                ))
            },
        )
        .collect()
}

fn listed_signature(
    entry: &Entry,
    config: &Config,
    publishers: &[TrustedPublisher],
    revoked: &[String],
) -> Value {
    let Some(key_id) = entry.publisher_key_id.as_str() else {
        return json!({"status":"unsigned","publisher":null,"detail":"Not signed: not installable from a registry"});
    };
    let claim = SignatureFile {
        key_id: key_id.to_owned(),
        signature: String::new(),
    };
    let (status, publisher, detail) =
        match verify_message(Some(&claim), publishers, revoked, "", |_, _| true) {
            SignatureCheck::Valid { publisher, .. } if config.publishers.contains(&publisher) => {
                let detail = format!("Signed by {publisher} (checked at preview)");
                ("valid", Some(publisher), detail)
            }
            SignatureCheck::Valid { publisher, .. } => (
                "unknown_key",
                None,
                format!("Signed by {publisher}, not a publisher trusted for this registry"),
            ),
            SignatureCheck::Untrusted {
                status,
                publisher,
                detail,
                ..
            } => (status, publisher, detail),
            _ => (
                "unknown_key",
                None,
                format!("Signed by a key not in plugins.trustedPublishers ({key_id})"),
            ),
        };
    json!({"status":status,"publisher":publisher,"detail":detail})
}

fn matches(entry: &Entry, q: &str, tag: &str) -> bool {
    (tag.is_empty() || entry.tags.iter().any(|listed| listed.to_lowercase() == tag)) && {
        let text = [
            entry.name.as_str(),
            entry.description.as_str(),
            entry.author.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .chain(entry.tags.iter().chain(&entry.skills).map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
        q.split_whitespace().all(|word| text.contains(word))
    }
}

pub(super) async fn list(
    state: &AppState,
    actor: &str,
    q: &str,
    tag: &str,
) -> Result<Value, Failure> {
    let settings = super::settings(state).await?;
    let configs = configured(&settings.service);
    let (publishers, revoked) = bundle::publisher_policy(&settings.service);
    let fetched = stream::iter(configs.clone().into_iter().map(|config| async move {
        let result = index(&config).await;
        (config, result)
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await;
    let q = name_key(q);
    let tag = name_key(tag);
    let mut errors = Vec::new();
    let mut problems = Vec::new();
    let mut listings = Vec::new();
    for (config, result) in &fetched {
        let index = match result {
            Ok(index) => index,
            Err(error) => {
                errors.push(json!({"registry":config.name,"error":error}));
                continue;
            }
        };
        let remaining = 50_usize.saturating_sub(problems.len());
        problems.extend(
            index
                .problems
                .iter()
                .take(remaining)
                .map(|problem| json!({"registry":config.name,"problem":problem})),
        );
        let mut by_name: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
        for entry in &index.entries {
            by_name.entry(&entry.name).or_default().push(entry);
        }
        for versions in by_name.values_mut() {
            versions.sort_by(|a, b| compare_versions(&b.version, &a.version));
            let Some((newest, older)) = versions.split_first() else {
                continue;
            };
            if !matches(newest, &q, &tag) {
                continue;
            }
            listings.push((
                config,
                *newest,
                older
                    .iter()
                    .map(|entry| entry.version.as_str())
                    .collect::<Vec<_>>(),
            ));
        }
    }
    listings.sort_by_key(|(config, entry, _)| (config.name.as_str(), entry.name.as_str()));
    let truncated = listings.len() > MAX_LISTINGS;
    listings.truncate(MAX_LISTINGS);
    let records = if listings.is_empty() {
        HashMap::new()
    } else {
        installed_records(state.db()?, actor).await?
    };
    let mut data = Vec::with_capacity(listings.len());
    for (config, entry, older) in listings {
        let record = records.get(&(config.name.clone(), config.url_key(), entry.name.clone()));
        data.push(listing(
            config,
            entry,
            &older,
            record,
            &publishers,
            &revoked,
        ));
    }
    Ok(json!({
        "registries":configs.iter().map(|cfg| cfg.name.as_str()).collect::<Vec<_>>(),
        "listings":data,"errors":errors,"problems":problems,"truncated":truncated,
    }))
}

fn listing(
    config: &Config,
    entry: &Entry,
    older: &[&str],
    record: Option<&Installed>,
    publishers: &[TrustedPublisher],
    revoked: &[String],
) -> Value {
    let mut result = json!(entry);
    result["registry"] = json!(config.name);
    result["olderVersions"] = json!(older);
    result["signature"] = listed_signature(entry, config, publishers, revoked);
    result["installedVersion"] = json!(record.map(|old| &old.version));
    result["installedContentHash"] = json!(record.map(|old| &old.hash));
    result["updateAvailable"] = json!(record.is_some_and(|old| {
        old.hash != entry.content_hash
            && compare_versions(&entry.version, &old.version).is_gt()
            && !old
                .history
                .iter()
                .any(|event| event.content_hash == entry.content_hash)
    }));
    result
}

static FETCHES: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(Mutex::default);

fn take_fetch(actor: &str) -> Result<(), Refusal> {
    let mut all = FETCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    if all.len() >= 10_000 {
        all.retain(|_, times| {
            times
                .last()
                .is_some_and(|last| now.duration_since(*last) < FETCH_WINDOW)
        });
    }
    let times = all.entry(actor.to_owned()).or_default();
    times.retain(|time| now.duration_since(*time) < FETCH_WINDOW);
    if times.len() >= MAX_REQUESTS {
        return Err(Refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "At most 30 registry previews and installs a minute; try again shortly".into(),
        ));
    }
    times.push(now);
    Ok(())
}

type Bundles = HashMap<String, (Instant, Arc<[u8]>)>;
static BUNDLES: LazyLock<Mutex<Bundles>> = LazyLock::new(Mutex::default);

fn cached_bundle(hash: &str) -> Option<Arc<[u8]>> {
    let cache = BUNDLES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .get(hash)
        .filter(|(expiry, _)| *expiry > Instant::now())
        .map(|(_, bytes)| bytes.clone())
}

fn cache_bundle(hash: String, bytes: Arc<[u8]>) {
    let mut cache = BUNDLES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    cache.retain(|_, (expiry, _)| *expiry > now);
    cache.insert(hash, (now + Duration::from_mins(10), bytes));
    while cache.len() > MAX_BUNDLES
        || cache.values().map(|(_, bytes)| bytes.len()).sum::<usize>() > MAX_CACHED_BYTES
    {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (expiry, _))| *expiry)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        cache.remove(&oldest);
    }
}

async fn download_entry(config: &Config, entry: &Entry) -> Result<Arc<[u8]>, Refusal> {
    if let Some(bytes) = cached_bundle(&entry.bundle_sha256) {
        return Ok(bytes);
    }
    let bytes = download_https(
        &GuardedFetch,
        &entry.bundle_url,
        MAX_BUNDLE_BYTES as u64,
        Duration::from_secs(15),
        false,
    )
    .await
    .map_err(|error| {
        Refusal::bad(format!(
            "The bundle of {} {} from the registry {} could not be downloaded: {}",
            entry.name,
            entry.version,
            config.name,
            public_error(&error)
        ))
    })?;
    let hash = format!("sha256:{:x}", Sha256::digest(&bytes));
    if hash != entry.bundle_sha256 {
        return Err(Refusal::bad(format!(
            "The bundle of {} {} hashes to {hash}, not to the {} the registry {} lists; not imported",
            entry.name, entry.version, entry.bundle_sha256, config.name
        )));
    }
    let bytes = Arc::<[u8]>::from(bytes);
    cache_bundle(hash, Arc::clone(&bytes));
    Ok(bytes)
}

async fn fetch(config: &Config, request: &Request) -> Result<(Entry, Import), Refusal> {
    let index = index(config).await.map_err(|error| {
        Refusal::bad(format!(
            "The registry {} could not be read: {error}",
            config.name
        ))
    })?;
    let entry = index
        .entries
        .iter()
        .find(|entry| entry.name == request.name && entry.version == request.version)
        .ok_or_else(|| {
            Refusal(
                StatusCode::NOT_FOUND,
                format!(
                    "The registry {} does not list {} {}",
                    config.name, request.name, request.version
                ),
            )
        })?;
    let bytes = download_entry(config, entry).await?;
    let mut import = bundle::downloaded_bundle(&bytes)?;
    let mismatch = |reason: &str| {
        Refusal::bad(format!(
            "The bundle does not match its listing in the registry {} ({reason}); not imported",
            config.name
        ))
    };
    if import.hash != entry.content_hash {
        return Err(mismatch(&format!(
            "content hash {}, listed {}",
            import.hash, entry.content_hash
        )));
    }
    let names = import
        .skills
        .iter()
        .filter_map(|skill| skill["name"].as_str());
    if !names.eq(entry.skills.iter().map(String::as_str)) {
        return Err(mismatch("its skills are not the ones listed"));
    }
    let key = import.signature.as_ref().map(|sig| sig.key_id.as_str());
    if key != entry.publisher_key_id.as_str() {
        return Err(mismatch(&format!(
            "signed by {}, listed as {}",
            key.unwrap_or("nobody"),
            entry.publisher_key_id.as_str().unwrap_or("unsigned")
        )));
    }
    import.source = "registry";
    import.url = Some(entry.bundle_url.clone());
    Ok((entry.clone(), import))
}

pub(super) async fn read(
    state: &AppState,
    actor: &str,
    request: Request,
) -> Result<Result<Import, Refusal>, Failure> {
    if let Err(refusal) = take_fetch(actor) {
        return Ok(Err(refusal));
    }
    let settings = super::settings(state).await?;
    let Some(config) = configured(&settings.service)
        .into_iter()
        .find(|cfg| cfg.name == request.registry)
    else {
        return Ok(Err(Refusal::bad(format!(
            "\"{}\" is not a skill registry configured here (skills.registries)",
            request.registry
        ))));
    };
    let (entry, mut import) = match fetch(&config, &request).await {
        Ok(ready) => ready,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let record = installed_records(state.db()?, actor).await?.remove(&(
        config.name.clone(),
        config.url_key(),
        request.name.clone(),
    ));
    if let Some(old) = &record
        && let Some(warning) = install_warning(&entry, old)
    {
        import.warnings.push(warning);
    }
    import.registry = Some(Source {
        config,
        request,
        installed: record,
    });
    Ok(Ok(import))
}

fn install_warning(entry: &Entry, old: &Installed) -> Option<String> {
    if entry.content_hash == old.hash {
        return Some(format!(
            "This is the content you installed as {} ({}); installing it changes nothing.",
            old.version, old.hash
        ));
    }
    let mut versions = Vec::new();
    for event in &old.history {
        if event.content_hash == entry.content_hash && !versions.contains(&event.version.as_str()) {
            versions.push(event.version.as_str());
        }
    }
    if !versions.is_empty() {
        Some(format!(
            "Possible rollback: this exact content was installed before as {}, and the registry now lists it as {}. A signature does not cover the version number; replacing your {} with it goes back to older content.",
            versions.join(", "),
            entry.version,
            old.version
        ))
    } else if !compare_versions(&entry.version, &old.version).is_gt() {
        Some(format!(
            "You installed {} ({}); this listing is {}, other content that is not newer. Replacing yours with it may go back to older content.",
            old.version, old.hash, entry.version
        ))
    } else {
        None
    }
}

pub(super) async fn record(
    tx: &mut PgConnection,
    actor: &str,
    source: &Source,
    hash: &str,
    ids: &[&str],
) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO skill_registry_installs (owner_key, registry, registry_url_sha256, name, version, content_hash, skill_ids, history)
         VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, jsonb_build_array($8::jsonb))
         ON CONFLICT (owner_key, registry, registry_url_sha256, name) DO UPDATE SET
           version = EXCLUDED.version, content_hash = EXCLUDED.content_hash, skill_ids = EXCLUDED.skill_ids,
           installed_at = now(), history = COALESCE(
             (SELECT jsonb_agg(event ORDER BY pos)
              FROM (SELECT event, pos FROM jsonb_array_elements(skill_registry_installs.history) WITH ORDINALITY AS old(event, pos)
                    WHERE NOT (event->>'version' = $5 AND event->>'contentHash' = $6)
                    ORDER BY pos DESC LIMIT 49) last), '[]'::jsonb) || EXCLUDED.history",
    )
    .bind(actor).bind(&source.config.name).bind(source.config.url_key()).bind(&source.request.name)
    .bind(&source.request.version).bind(hash).bind(json!(ids).to_string())
    .bind(json!({"version":source.request.version,"contentHash":hash,"installedAt":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)}).to_string())
    .execute(tx).await?;
    Ok(())
}

#[cfg(test)]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entry(name: &str, url: &str) -> Value {
        let hash = format!("sha256:{}", "0".repeat(64));
        json!({
            "name": name, "version": "1.0.0-rc.2", "description": "Example registry skill",
            "publisherKeyId": null, "skills": ["Example skill"], "bundleUrl": url,
            "contentHash": hash, "bundleSha256": hash,
        })
    }

    #[test]
    fn registry_preserves_valid_entries_and_skips_duplicates_and_private_urls() {
        let valid = test_entry("valid", "https://example.invalid/bundle");
        let duplicate = test_entry("duplicate", "https://example.invalid/bundle");
        let private = test_entry("private", "https://127.0.0.1/bundle");
        let doc = json!({
            "format":"octipus-skill-index","version":1,"entries":[valid,duplicate.clone(),private,duplicate]
        });
        let index = parse_index(doc.to_string().as_bytes()).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].name, "valid");
        assert!(
            index
                .problems
                .iter()
                .any(|problem| problem.contains("duplicate"))
        );
        assert!(
            index
                .problems
                .iter()
                .any(|problem| problem.contains("private"))
        );
        assert!(!version_ok("1.0.0-01"));
        assert!(!version_ok("1.0.0+build"));
        assert!(version_ok("1.0.0-rc.2"));
    }
}
