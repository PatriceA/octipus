//! Registry indexes, v1 (`parseRegistryIndex`) and v2 (`index-v2.ts`), parsed
//! strictly: every byte hostile until checked.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

use super::{
    dedup, is_markdown_control, iso_time, lifetime_problem, line_problem, safe_text, sorted_unique,
    str_of,
};
use crate::remote::normalize_sha256;

/// `MAX_INDEX_LIFETIME_DAYS`.
pub const MAX_INDEX_LIFETIME_DAYS: i64 = 45;
/// `INDEX_SCHEMA_VERSION`.
pub const INDEX_SCHEMA_VERSION: i64 = 2;
const MAX_INDEX_ENTRIES: usize = 5000;
const MAX_INDEX_REVOCATIONS: usize = 2000;
const MAX_README_CHARS: usize = 200_000;
const MAX_CHANGELOG_CHARS: usize = 100_000;

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| unreachable!("{e}"))
}
static NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9-]{1,49}$"));
static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$"));
static CORE_SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\d{1,6}\.\d{1,6}\.\d{1,6}$"));
static CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9-]{0,39}$"));
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9-]{0,23}$"));
static HASH_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^sha256:[0-9a-f]{64}$"));
static HEX_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-f]{64}$"));
static KEY_ID_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^ed25519:[0-9a-f]{64}$"));

/// A listed package (`IndexEntry`; v1 entries have the v2 fields empty).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexEntry {
    pub registry: String,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub url: String,
    pub sha256: String,
    pub content_hash: Option<String>,
    pub api_version: Option<String>,
    pub min_octipus: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub icon: Option<String>,
    pub screenshots: Vec<String>,
    pub homepage: Option<String>,
    /// `{ name, url }`.
    pub author: Option<Value>,
    pub readme: Option<String>,
    pub changelog: Option<String>,
    pub publisher: Option<String>,
    pub license: Option<String>,
    pub published_at: Option<String>,
    /// The `PluginPermissionsSummary`, in its schema's key order.
    pub permissions: Option<Value>,
    pub deprecated: Option<String>,
}

impl IndexEntry {
    fn v1(
        registry: &str,
        name: String,
        version: String,
        description: Option<String>,
        url: String,
        sha256: String,
    ) -> Self {
        Self {
            registry: registry.to_owned(),
            name,
            version,
            description,
            url,
            sha256,
            content_hash: None,
            api_version: None,
            min_octipus: None,
            title: None,
            summary: None,
            category: None,
            tags: Vec::new(),
            icon: None,
            screenshots: Vec::new(),
            homepage: None,
            author: None,
            readme: None,
            changelog: None,
            publisher: None,
            license: None,
            published_at: None,
            permissions: None,
            deprecated: None,
        }
    }

    /// The v1 listing shape of `GET /registry` (`v1Shape`), with `installedVersion`.
    #[must_use]
    pub fn v1_view(&self, installed: Option<&str>) -> Value {
        json!({
            "registry": self.registry, "name": self.name, "version": self.version,
            "description": self.description.as_deref().map(|d| d.chars().take(500).collect::<String>()),
            "url": self.url, "sha256": self.sha256, "installedVersion": installed,
        })
    }
}

/// A revoked package version or key an index lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexRevocations {
    /// `(name, version, reason)`.
    pub packages: Vec<(String, String, String)>,
    /// `(keyId, reason)`.
    pub keys: Vec<(String, String)>,
}

/// `ParsedIndex`.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedIndex {
    pub schema: u8,
    /// ms since the epoch.
    pub generated_at: Option<i64>,
    pub expires: Option<i64>,
    pub entries: Vec<IndexEntry>,
    pub revoked: IndexRevocations,
    pub problems: Vec<String>,
}

/// `requireHttps`, normalised (`new URL(x).toString()`).
fn https(value: &str) -> Option<Url> {
    let u = Url::parse(value).ok()?;
    (u.scheme() == "https" && u.username().is_empty() && u.password().is_none()).then_some(u)
}

/// `fetchableUrl`: https, no credentials, no fragment, optionally on `same_origin_as`'s origin.
#[must_use]
pub fn fetchable_url(value: &str, same_origin_as: Option<&str>) -> Option<String> {
    if value.encode_utf16().count() > 2000 || value.contains('#') {
        return None;
    }
    let u = https(value)?;
    if let Some(other) = same_origin_as
        && Url::parse(other).ok()?.origin() != u.origin()
    {
        return None;
    }
    Some(u.to_string())
}

/// `displayUrl`: https, no credentials.
#[must_use]
pub fn display_url(value: Option<&Value>) -> Option<String> {
    let v = value?.as_str()?;
    if v.encode_utf16().count() > 300 {
        return None;
    }
    https(v).map(|u| u.to_string())
}

/// `assetUrl`: https on the registry's origin under `/<name>/`, no query.
#[must_use]
pub fn asset_url(value: Option<&Value>, registry_url: &str, name: &str) -> Option<String> {
    let url = fetchable_url(value?.as_str()?, Some(registry_url))?;
    let parsed = Url::parse(&url).ok()?;
    let prefix = format!("/{name}/");
    (parsed.query().is_none()
        && parsed.path().starts_with(&prefix)
        && parsed.path().len() > prefix.len())
    .then_some(url)
}

/// `indexSignatureUrl`: `.sig` appended to the path, the query kept.
///
/// # Errors
/// Node's `RemoteFetchError` message.
pub fn index_signature_url(index_url: &str) -> Result<String, String> {
    let mut u = Url::parse(index_url).map_err(|_| format!("Not a URL: {index_url}"))?;
    if u.scheme() != "https" {
        return Err(format!(
            "Only https URLs are fetched ({}: refused)",
            u.scheme()
        ));
    }
    if u.fragment().is_some() || index_url.contains('#') {
        return Err(format!(
            "A registry URL with a fragment (#…) is refused when it names a publisher: {index_url}"
        ));
    }
    let path = format!("{}.sig", u.path());
    u.set_path(&path);
    Ok(u.to_string())
}

/// `parseRegistryIndex` (v1).
#[must_use]
pub fn parse_registry_index(json: &Value, registry: &str) -> (Vec<IndexEntry>, Vec<String>) {
    let mut problems = Vec::new();
    let mut entries = Vec::new();
    let Some(list) = json
        .as_object()
        .and_then(|o| o.get("packages"))
        .and_then(Value::as_array)
    else {
        return (
            entries,
            vec!["The index is not { \"packages\": [...] }".into()],
        );
    };
    for (i, raw) in list.iter().enumerate() {
        let at = format!("packages[{i}]");
        let Some(p) = raw.as_object() else {
            problems.push(format!("{at}: not an object"));
            continue;
        };
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| NAME_RE.is_match(n));
        let version = p
            .get("version")
            .and_then(Value::as_str)
            .filter(|v| SEMVER_RE.is_match(v));
        let sha256 = p
            .get("sha256")
            .and_then(Value::as_str)
            .and_then(normalize_sha256);
        let url = p
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| u.encode_utf16().count() <= 2000)
            .and_then(https)
            .map(|u| u.to_string());
        let bad_desc = p
            .get("description")
            .is_some_and(|d| !d.is_null() && !d.is_string());
        let wrong: Vec<&str> = [
            (name.is_none(), "name"),
            (version.is_none(), "version"),
            (url.is_none(), "url (https)"),
            (sha256.is_none(), "sha256"),
            (bad_desc, "description"),
        ]
        .into_iter()
        .filter_map(|(bad, what)| bad.then_some(what))
        .collect();
        let (Some(name), Some(version), Some(url), Some(sha256), false) =
            (name, version, url, sha256, bad_desc)
        else {
            let label = p
                .get("name")
                .and_then(Value::as_str)
                .map(|n| format!(" ({})", safe_text(n, 50)))
                .unwrap_or_default();
            problems.push(format!(
                "{at}{label}: {} missing or not valid",
                wrong.join(", ")
            ));
            continue;
        };
        let description = p
            .get("description")
            .and_then(Value::as_str)
            .map(|d| safe_text(d, 500));
        entries.push(IndexEntry::v1(
            registry,
            name.to_owned(),
            version.to_owned(),
            description,
            url,
            sha256,
        ));
    }
    (entries, problems)
}

/// Why the index as a whole is refused (`IndexFormatError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct IndexFormatError(pub String);

/// `parseIndexDocument(json, registry, { tarballSameOrigin, strict })`.
///
/// # Errors
/// An unknown schema, a malformed v2 header or `revoked`, or (strict) a missing or too long `expires`.
#[allow(clippy::too_many_lines)] // Node's checks, in Node's order
pub fn parse_index_document(
    json: &Value,
    registry: (&str, &str),
    same_origin: bool,
    strict: bool,
) -> Result<ParsedIndex, IndexFormatError> {
    let (reg_name, reg_url) = registry;
    let Some(raw) = json.as_object() else {
        return Err(IndexFormatError("The index is not a JSON object".into()));
    };
    let schema = raw.get("schema");
    if schema.is_none() || schema == Some(&json!(1)) {
        let (entries, mut problems) = parse_registry_index(json, reg_name);
        let total = entries.len();
        let kept: Vec<IndexEntry> = if same_origin {
            entries
                .into_iter()
                .filter(|e| fetchable_url(&e.url, Some(reg_url)).is_some())
                .collect()
        } else {
            entries
        };
        if kept.len() != total {
            problems.push(format!(
                "{} entries with a tarball off the registry's origin skipped",
                total - kept.len()
            ));
        }
        return Ok(ParsedIndex {
            schema: 1,
            generated_at: None,
            expires: None,
            entries: kept,
            revoked: IndexRevocations::default(),
            problems: problems.iter().map(|p| safe_text(p, 500)).collect(),
        });
    }
    let n = schema
        .and_then(Value::as_f64)
        .filter(|f| f.fract() == 0.0)
        .ok_or_else(|| IndexFormatError("The index \"schema\" is not a whole number".into()))?;
    #[allow(clippy::cast_possible_truncation)] // a whole number checked above
    let n = n as i64;
    if n > INDEX_SCHEMA_VERSION {
        return Err(IndexFormatError(format!(
            "The index is schema {n}; this host reads up to {INDEX_SCHEMA_VERSION}: update Octipus"
        )));
    }
    if n != 2 {
        return Err(IndexFormatError(format!(
            "The index \"schema\" {n} is not one this host reads"
        )));
    }
    let top_problem = |p: String| {
        IndexFormatError(format!(
            "The index does not fit index v2: {}",
            safe_text(&p, 500)
        ))
    };
    let generated_at = raw
        .get("generatedAt")
        .and_then(Value::as_str)
        .and_then(iso_time)
        .ok_or_else(|| top_problem("generatedAt: an ISO date-time with a zone".into()))?;
    let expires = match raw.get("expires") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(iso_time)
                .ok_or_else(|| top_problem("expires: an ISO date-time with a zone".into()))?,
        ),
    };
    if let Some(value) = raw.get("publisher").filter(|value| !value.is_null())
        && value
            .as_str()
            .is_none_or(|text| line_problem(text, 100).is_some())
    {
        return Err(top_problem("publisher: Invalid".into()));
    }
    if raw
        .get("url")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.encode_utf16().count() > 2000))
    {
        return Err(top_problem("url: Invalid".into()));
    }
    let packages = raw
        .get("packages")
        .and_then(Value::as_array)
        .filter(|p| p.len() <= MAX_INDEX_ENTRIES)
        .ok_or_else(|| top_problem("packages: Invalid".into()))?;
    if let Some(extra) = raw.keys().find(|k| {
        ![
            "schema",
            "generatedAt",
            "expires",
            "publisher",
            "url",
            "packages",
            "revoked",
        ]
        .contains(&k.as_str())
    }) {
        // ponytail: zod's z.object strips unknown top-level keys; kept as is (no refusal).
        let _ = extra;
    }
    if strict {
        let Some(exp) = expires else {
            return Err(IndexFormatError(format!(
                "The index has no \"expires\"; this registry's index must expire at most {MAX_INDEX_LIFETIME_DAYS} days after it was generated"
            )));
        };
        if let Some(p) = lifetime_problem(generated_at, exp, MAX_INDEX_LIFETIME_DAYS) {
            return Err(IndexFormatError(format!(
                "The index \"expires\" is refused: {p}"
            )));
        }
    }
    let revoked = parse_revoked(raw.get("revoked")).map_err(top_problem)?;
    let mut problems = Vec::new();
    let mut entries = Vec::new();
    for (i, item) in packages.iter().enumerate() {
        let label = format!(
            "packages[{i}]{}",
            item.get("name")
                .and_then(Value::as_str)
                .map(|n| format!(" ({})", safe_text(n, 50)))
                .unwrap_or_default()
        );
        match parse_entry(item, reg_name, reg_url, same_origin) {
            Ok(e) => entries.push(e),
            Err(p) => problems.push(format!("{label}: {p}")),
        }
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for e in &entries {
        *seen.entry(format!("{}@{}", e.name, e.version)).or_default() += 1;
    }
    let entries: Vec<IndexEntry> = entries
        .into_iter()
        .filter(|e| {
            if seen[&format!("{}@{}", e.name, e.version)] == 1 {
                return true;
            }
            problems.push(format!(
                "{} {} is listed more than once; skipped",
                e.name, e.version
            ));
            false
        })
        .collect();
    Ok(ParsedIndex {
        schema: 2,
        generated_at: Some(generated_at),
        expires,
        entries,
        revoked,
        problems: problems.iter().map(|p| safe_text(p, 500)).collect(),
    })
}

fn parse_revoked(v: Option<&Value>) -> Result<IndexRevocations, String> {
    let mut out = IndexRevocations::default();
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(out);
    };
    let list = v
        .as_array()
        .filter(|l| l.len() <= MAX_INDEX_REVOCATIONS)
        .ok_or("revoked: Invalid")?;
    for (i, r) in list.iter().enumerate() {
        let bad = || format!("revoked.{i}: Invalid input");
        let o = r.as_object().ok_or_else(bad)?;
        let reason = match o.get("reason") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) if line_problem(s, 500).is_none() => s.clone(),
            _ => return Err(bad()),
        };
        let allowed = |keys: &[&str]| o.keys().all(|k| keys.contains(&k.as_str()));
        if let Some(k) = o.get("keyId") {
            let k = k
                .as_str()
                .filter(|k| k.len() <= 80 && KEY_ID_RE.is_match(k))
                .ok_or_else(bad)?;
            if !allowed(&["keyId", "reason"]) {
                return Err(bad());
            }
            out.keys.push((k.to_owned(), reason));
        } else {
            let name = o
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| NAME_RE.is_match(n))
                .ok_or_else(bad)?;
            let version = o
                .get("version")
                .and_then(Value::as_str)
                .filter(|v| v.len() <= 100 && SEMVER_RE.is_match(v))
                .ok_or_else(bad)?;
            if !allowed(&["name", "version", "reason"]) {
                return Err(bad());
            }
            out.packages
                .push((name.to_owned(), version.to_owned(), reason));
        }
    }
    Ok(out)
}

fn opt_line(e: &Map<String, Value>, key: &str, max: usize) -> Result<Option<String>, String> {
    match e.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if line_problem(s, max).is_none() => Ok(Some(s.clone())),
        _ => Err(format!("{key}: Invalid")),
    }
}

fn opt_str(
    e: &Map<String, Value>,
    key: &str,
    max: usize,
    re: Option<&Regex>,
) -> Result<Option<String>, String> {
    match e.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s))
            if s.encode_utf16().count() <= max && re.is_none_or(|r| r.is_match(s)) =>
        {
            Ok(Some(s.clone()))
        }
        _ => Err(format!("{key}: Invalid")),
    }
}

fn opt_markdown(e: &Map<String, Value>, key: &str, max: usize) -> Result<Option<String>, String> {
    match e.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s))
            if s.encode_utf16().count() <= max && !s.chars().any(is_markdown_control) =>
        {
            Ok(Some(s.clone()))
        }
        _ => Err(format!("{key}: Invalid")),
    }
}

// ponytail: zod's issue texts are approximated ("<path>: Invalid"); entry
// acceptance follows the schema. Port the exact messages if a client parses them.
#[allow(clippy::too_many_lines)] // the entry schema, field by field
fn parse_entry(
    item: &Value,
    registry: &str,
    reg_url: &str,
    same_origin: bool,
) -> Result<IndexEntry, String> {
    let e = item.as_object().ok_or("value: Expected object")?;
    let req = |key: &str, max: usize, r: &Regex| -> Result<String, String> {
        e.get(key)
            .and_then(Value::as_str)
            .filter(|s| s.encode_utf16().count() <= max && r.is_match(s))
            .map(str::to_owned)
            .ok_or_else(|| format!("{key}: Invalid"))
    };
    let name = req("name", 50, &NAME_RE)?;
    let version = req("version", 100, &SEMVER_RE)?;
    let description = opt_line(e, "description", 2000)?;
    let url_raw = e
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| s.encode_utf16().count() <= 2000)
        .ok_or("url: Invalid")?;
    let sha_raw = e
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 80)
        .ok_or("sha256: Invalid")?;
    let content_hash = req("contentHash", 80, &HASH_RE)?;
    let api_version = req("apiVersion", 100, &SEMVER_RE)?;
    let min_octipus = opt_str(e, "minOctipus", 100, Some(&CORE_SEMVER_RE))?;
    let title = opt_line(e, "title", 100)?;
    let summary = opt_line(e, "summary", 200)?;
    let category = opt_str(e, "category", 40, Some(&CATEGORY_RE))?;
    let tags = match e.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(t)) if t.len() <= 8 => t
            .iter()
            .map(|x| {
                x.as_str()
                    .filter(|s| s.len() <= 24 && TAG_RE.is_match(s))
                    .map(str::to_owned)
                    .ok_or("tags: Invalid")
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err("tags: Invalid".into()),
    };
    let icon_raw = opt_str(e, "icon", 500, None)?;
    let shots = match e.get("screenshots") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(s))
            if s.len() <= 6
                && s.iter()
                    .all(|x| x.as_str().is_some_and(|v| v.encode_utf16().count() <= 500)) =>
        {
            s.clone()
        }
        _ => return Err("screenshots: Invalid".into()),
    };
    let homepage = opt_str(e, "homepage", 300, None)?;
    let author = match e.get("author") {
        None | Some(Value::Null) => None,
        Some(Value::Object(a)) => {
            let n = a
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty() && line_problem(n, 80).is_none())
                .ok_or("author.name: Invalid")?;
            let u = opt_str(a, "url", 300, None).map_err(|_| "author.url: Invalid")?;
            if a.keys().any(|k| k != "name" && k != "url") {
                return Err("author: Unrecognized key".into());
            }
            Some(json!({ "name": n, "url": display_url(u.map(Value::String).as_ref()) }))
        }
        _ => return Err("author: Invalid".into()),
    };
    let readme = opt_markdown(e, "readme", MAX_README_CHARS)?;
    let changelog = opt_markdown(e, "changelog", MAX_CHANGELOG_CHARS)?;
    let publisher = opt_line(e, "publisher", 100)?;
    let license = opt_line(e, "license", 100)?;
    let published_at = match e.get("publishedAt") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if iso_time(s).is_some() => Some(s.clone()),
        _ => return Err("publishedAt: an ISO date-time with a zone".into()),
    };
    if let Some(k) = e.get("keyId").filter(|k| !k.is_null())
        && !k
            .as_str()
            .is_some_and(|k| k.len() <= 80 && KEY_ID_RE.is_match(k))
    {
        return Err("keyId: a key id, ed25519:<64 hex>".into());
    }
    let permissions = parse_permissions(e.get("permissions").ok_or("permissions: Required")?)
        .map_err(|p| format!("permissions.{p}"))?;
    let deprecated = opt_line(e, "deprecated", 300)?;
    let url = fetchable_url(url_raw, same_origin.then_some(reg_url));
    let sha256 = normalize_sha256(sha_raw);
    let (Some(url), Some(sha256)) = (url, sha256) else {
        return Err(
            if fetchable_url(url_raw, same_origin.then_some(reg_url)).is_none() {
                format!(
                    "url (https{}, no credentials or fragment) missing or not valid",
                    if same_origin {
                        ", on the registry's origin"
                    } else {
                        ""
                    }
                )
            } else {
                "sha256 missing or not valid".into()
            },
        );
    };
    if str_of(&permissions, "name") != name
        || str_of(&permissions, "version") != version
        || str_of(&permissions, "apiVersion") != api_version
    {
        return Err("permissions name, version and apiVersion must be the entry's".into());
    }
    Ok(IndexEntry {
        registry: registry.to_owned(),
        icon: asset_url(icon_raw.map(Value::String).as_ref(), reg_url, &name),
        screenshots: shots
            .iter()
            .filter_map(|s| asset_url(Some(s), reg_url, &name))
            .collect(),
        homepage: display_url(homepage.map(Value::String).as_ref()),
        tags: dedup(tags),
        name,
        version,
        description,
        url,
        sha256,
        content_hash: Some(content_hash),
        api_version: Some(api_version),
        min_octipus,
        title,
        summary,
        category,
        author,
        readme,
        changelog,
        publisher,
        license,
        published_at,
        permissions: Some(permissions),
        deprecated,
    })
}

fn str_list(
    p: &Map<String, Value>,
    key: &str,
    max_items: usize,
    max_len: usize,
    default: bool,
) -> Result<Vec<String>, String> {
    match p.get(key) {
        None if default => Ok(Vec::new()),
        Some(Value::Array(a)) if a.len() <= max_items => a
            .iter()
            .map(|x| {
                x.as_str()
                    .filter(|s| line_problem(s, max_len).is_none())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key}: Invalid"))
            })
            .collect(),
        _ => Err(format!("{key}: Invalid")),
    }
}

/// `indexPermissionsSchema`: the summary in its schema's key order, defaults filled.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // the permissions schema, field by field
fn parse_permissions(v: &Value) -> Result<Value, String> {
    const KEYS: [&str; 19] = [
        "name",
        "version",
        "apiVersion",
        "runtime",
        "host",
        "network",
        "secrets",
        "settings",
        "store",
        "tools",
        "effects",
        "contributions",
        "pages",
        "ui",
        "dashboards",
        "trustedInput",
        "maxProtection",
        "companions",
        "providers",
    ];
    let p = v.as_object().ok_or("value: Expected object")?;
    if let Some(k) = p.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!("{}: Unrecognized key", safe_text(k, 50)));
    }
    let s = |k: &str, max: usize, r: Option<&Regex>| -> Result<Value, String> {
        p.get(k)
            .and_then(Value::as_str)
            .filter(|x| x.encode_utf16().count() <= max && r.is_none_or(|r| r.is_match(x)))
            .map(Value::from)
            .ok_or_else(|| format!("{k}: Invalid"))
    };
    let mut out = Map::new();
    out.insert("name".into(), s("name", 50, None)?);
    out.insert("version".into(), s("version", 100, Some(&SEMVER_RE))?);
    out.insert("apiVersion".into(), s("apiVersion", 100, Some(&SEMVER_RE))?);
    let runtime = s("runtime", 20, None)?;
    if !["package", "in-process", "wasm"].contains(&runtime.as_str().unwrap_or("")) {
        return Err("runtime: Invalid enum value".into());
    }
    out.insert("runtime".into(), runtime);
    let host = str_list(p, "host", 30, 40, false)?;
    let network = str_list(p, "network", 50, 300, false)?;
    let secrets = str_list(p, "secrets", 100, 100, true)?;
    let settings = str_list(p, "settings", 100, 100, true)?;
    if !(sorted_unique(&host)
        && sorted_unique(&network)
        && sorted_unique(&secrets)
        && sorted_unique(&settings))
    {
        return Err(
            "value: host, network, secrets and settings are sorted lists without repeats".into(),
        );
    }
    out.insert("host".into(), json!(host));
    out.insert("network".into(), json!(network));
    out.insert("secrets".into(), json!(secrets));
    out.insert("settings".into(), json!(settings));
    let store = match p.get("store") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(st))
            if st.len() == 1
                && st
                    .get("quotaBytes")
                    .and_then(Value::as_u64)
                    .is_some_and(|q| (1024..=20 * 1024 * 1024).contains(&q))
                && st["quotaBytes"].is_u64() =>
        {
            Value::Object(st.clone())
        }
        _ => return Err("store: Invalid".into()),
    };
    out.insert("store".into(), store);
    let tools = p
        .get("tools")
        .and_then(Value::as_array)
        .filter(|t| t.len() <= 200)
        .ok_or("tools: Invalid")?;
    for t in tools {
        let ok = t.as_object().is_some_and(|o| {
            o.len() == 2
                && o.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| line_problem(n, 64).is_none())
                && o.get("effect")
                    .and_then(Value::as_str)
                    .is_some_and(|e| ["read", "write", "external"].contains(&e))
        });
        if !ok {
            return Err("tools: Invalid".into());
        }
    }
    out.insert("tools".into(), Value::Array(tools.clone()));
    let effects = p
        .get("effects")
        .and_then(Value::as_object)
        .filter(|e| {
            e.len() == 3
                && ["read", "write", "external"]
                    .iter()
                    .all(|k| e.get(*k).and_then(Value::as_u64).is_some_and(|n| n <= 200))
        })
        .ok_or("effects: Invalid")?;
    out.insert("effects".into(), Value::Object(effects.clone()));
    let c = p
        .get("contributions")
        .and_then(Value::as_object)
        .ok_or("contributions: Invalid")?;
    if !(c.get("commands").is_some_and(Value::is_array)
        && c.get("schedules").is_some_and(Value::is_array)
        && c.get("events").is_some_and(Value::is_array)
        && c.contains_key("prompt")
        && c.contains_key("context"))
    {
        return Err("contributions: Invalid".into());
    }
    out.insert("contributions".into(), Value::Object(c.clone()));
    let pages = p
        .get("pages")
        .and_then(Value::as_array)
        .filter(|x| x.len() <= 100)
        .ok_or("pages: Invalid")?;
    out.insert("pages".into(), Value::Array(pages.clone()));
    let ui = match p.get("ui") {
        Some(Value::Null) => Value::Null,
        Some(Value::Object(u))
            if u.get("dir").is_some_and(Value::is_string)
                && u.get("sha256").is_some_and(|h| {
                    h.is_null() || h.as_str().is_some_and(|h| HEX_RE.is_match(h))
                }) =>
        {
            Value::Object(u.clone())
        }
        _ => return Err("ui: Invalid".into()),
    };
    out.insert("ui".into(), ui);
    out.insert(
        "dashboards".into(),
        match p.get("dashboards") {
            None => json!([]),
            Some(Value::Array(d)) if d.len() <= 10 => Value::Array(d.clone()),
            _ => return Err("dashboards: Invalid".into()),
        },
    );
    out.insert(
        "trustedInput".into(),
        p.get("trustedInput")
            .filter(|v| v.is_boolean())
            .cloned()
            .ok_or("trustedInput: Invalid")?,
    );
    out.insert(
        "maxProtection".into(),
        p.get("maxProtection")
            .filter(|v| v.as_u64().is_some_and(|n| (1..=4).contains(&n)))
            .cloned()
            .ok_or("maxProtection: Invalid")?,
    );
    if let Some(c) = p.get("companions") {
        out.insert("companions".into(), c.clone());
    }
    if let Some(providers) = p.get("providers") {
        // What an update is compared by: the shape must be the summary's.
        let line = |v: &Value| v.as_str().is_some_and(|s| line_problem(s, 100).is_none());
        let ok = providers.as_array().is_some_and(|a| {
            a.len() <= 5
                && a.iter().all(|x| {
                    x.as_object().is_some_and(|o| o.len() == 3)
                        && line(&x["id"])
                        && line(&x["tool"])
                        && x["models"]
                            .as_array()
                            .is_some_and(|m| m.len() <= 50 && m.iter().all(line))
                })
        });
        if !ok {
            return Err("providers: Invalid".into());
        }
        out.insert("providers".into(), providers.clone());
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG: (&str, &str) = ("marketplace", "https://plugins.example/index.json");

    fn perms(name: &str, version: &str) -> Value {
        json!({
            "name": name, "version": version, "apiVersion": "1.0.0", "runtime": "package",
            "host": ["notes:read"], "network": [], "tools": [{ "name": "t", "effect": "read" }],
            "effects": { "read": 1, "write": 0, "external": 0 },
            "contributions": { "commands": [], "schedules": [], "events": [], "prompt": null, "context": null },
            "pages": [], "ui": null, "trustedInput": false, "maxProtection": 4,
        })
    }

    fn entry(name: &str, version: &str) -> Value {
        json!({
            "name": name, "version": version, "url": format!("https://plugins.example/{name}/{version}.tgz"),
            "sha256": "a".repeat(64), "contentHash": format!("sha256:{}", "b".repeat(64)), "apiVersion": "1.0.0",
            "icon": format!("https://plugins.example/{name}/icon.png"),
            "screenshots": ["https://evil.example/x/y.png", format!("https://plugins.example/{name}/s.png")],
            "permissions": perms(name, version),
        })
    }

    #[test]
    fn v1_index_keeps_good_entries_and_reports_bad_ones() {
        let (entries, problems) = parse_registry_index(
            &json!({ "packages": [
                { "name": "good-one", "version": "1.0.0", "url": "https://x.example/a.tgz", "sha256": "A".repeat(64), "description": "hi\u{202E}" },
                { "name": "bad", "version": "x", "url": "http://x/a", "sha256": "1" },
                7,
            ] }),
            "r",
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].sha256, format!("sha256:{}", "a".repeat(64)));
        assert_eq!(entries[0].description.as_deref(), Some("hi"));
        assert_eq!(
            problems,
            vec![
                "packages[1] (bad): version, url (https), sha256 missing or not valid".to_owned(),
                "packages[2]: not an object".to_owned(),
            ]
        );
        assert_eq!(
            parse_registry_index(&json!([]), "r").1,
            vec!["The index is not { \"packages\": [...] }".to_owned()]
        );
    }

    #[test]
    fn v2_index_is_strict() {
        let doc = json!({
            "schema": 2, "generatedAt": "2026-12-01T00:00:00Z", "expires": "2026-12-30T00:00:00Z",
            "packages": [entry("alpha", "1.0.0"), entry("dup", "1.0.0"), entry("dup", "1.0.0"), { "name": "broken" }],
            "revoked": [{ "name": "alpha", "version": "0.9.0", "reason": "bad" }, { "keyId": format!("ed25519:{}", "c".repeat(64)) }],
        });
        let p = parse_index_document(&doc, REG, true, true).unwrap();
        assert_eq!(p.schema, 2);
        assert_eq!(p.entries.len(), 1);
        let a = &p.entries[0];
        assert_eq!(
            a.icon.as_deref(),
            Some("https://plugins.example/alpha/icon.png")
        );
        assert_eq!(
            a.screenshots,
            vec!["https://plugins.example/alpha/s.png".to_owned()]
        );
        assert_eq!(
            p.revoked.packages,
            vec![("alpha".into(), "0.9.0".into(), "bad".into())]
        );
        assert_eq!(p.revoked.keys.len(), 1);
        assert!(
            p.problems
                .iter()
                .any(|x| x == "dup 1.0.0 is listed more than once; skipped")
        );
        assert!(
            p.problems
                .iter()
                .any(|x| x.starts_with("packages[3] (broken): "))
        );
        // Strict: expires required and bounded.
        let mut no_exp = doc.clone();
        no_exp.as_object_mut().unwrap().remove("expires");
        assert!(
            parse_index_document(&no_exp, REG, true, true)
                .unwrap_err()
                .0
                .starts_with("The index has no \"expires\"")
        );
        let mut long = doc.clone();
        long["expires"] = json!("2027-03-01T00:00:00Z");
        assert!(
            parse_index_document(&long, REG, true, true)
                .unwrap_err()
                .0
                .starts_with("The index \"expires\" is refused")
        );
        // Schema 3 is refused; a malformed revocation refuses the whole index.
        assert_eq!(
            parse_index_document(&json!({ "schema": 3 }), REG, false, false)
                .unwrap_err()
                .0,
            "The index is schema 3; this host reads up to 2: update Octipus"
        );
        let mut bad_rev = doc;
        bad_rev["revoked"] = json!([{ "name": "x" }]);
        assert!(parse_index_document(&bad_rev, REG, false, false).is_err());
    }

    #[test]
    fn urls() {
        assert_eq!(
            index_signature_url("https://x.example/index.json?v=2").unwrap(),
            "https://x.example/index.json.sig?v=2"
        );
        assert!(index_signature_url("https://x.example/i.json#a").is_err());
        assert_eq!(
            fetchable_url("https://a.example/x", Some("https://b.example/")),
            None
        );
        assert_eq!(
            asset_url(
                Some(&json!("https://a.example/p/i.png?x=1")),
                "https://a.example/i.json",
                "p"
            ),
            None
        );
        assert_eq!(
            asset_url(
                Some(&json!("https://a.example/p/")),
                "https://a.example/i.json",
                "p"
            ),
            None
        );
    }
}
