//! The built-in marketplace and registries, the pure parts
//! (`marketplace-config.ts`, `marketplace-keys*.ts`, `index-v2.ts`,
//! `listing-text.ts`, `revocations.ts` state rules, `marketplace.ts`
//! compatibility, `marketplace-assets.ts` sniffing,
//! `shared/plugin-permissions.ts`). No database, no network: the front
//! (`octipus-api` `routes/plugin_market`) reads and stores.

#![allow(clippy::implicit_hasher)] // the sets are built by the front with the default hasher

pub mod index;
pub mod keys;
pub mod permissions;

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::manifest::api_version_problem;
use crate::service::compare_versions;
use crate::signing::{key_id, parse_public_key};

pub use index::{IndexEntry, ParsedIndex};

/// `MARKETPLACE_URL`.
pub const MARKETPLACE_URL: &str = "https://plugins.octipus.cc/index.json";
/// `MARKETPLACE_PUBLISHER`.
pub const MARKETPLACE_PUBLISHER: &str = "Octipus";
/// `MARKETPLACE_REGISTRY`.
pub const MARKETPLACE_REGISTRY: &str = "marketplace";
/// `MARKETPLACE_UNCONFIGURED_MESSAGE`.
pub const MARKETPLACE_UNCONFIGURED_MESSAGE: &str =
    "The Octipus marketplace is not configured in this build";
/// `MARKETPLACE_OFF_MESSAGE`.
pub const MARKETPLACE_OFF_MESSAGE: &str =
    "The Octipus marketplace is turned off (plugins.marketplace is false)";

/// `MARKETPLACE_ROOT_KEYS.root`.
pub const BUILT_IN_ROOT: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAMxrCbKOaW2S7N2vmOMQbk607b5hX1rFWVbwkTq+ua/8=\n-----END PUBLIC KEY-----\n";
/// `MARKETPLACE_ROOT_KEYS.rootBackup`.
pub const BUILT_IN_ROOT_BACKUP: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAdVsJCRh8prqQwi4B2eZj1x9YvTr53TUqFD1Yrk1iZiY=\n-----END PUBLIC KEY-----\n";

/// A root key (`RootKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootKey {
    /// `root` or `rootBackup`.
    pub role: &'static str,
    pub public_key: String,
    pub key_id: String,
}

/// `MarketplaceSettings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketplaceSettings {
    Off,
    Unconfigured {
        url: String,
        reason: String,
    },
    Ready {
        url: String,
        keys_url: String,
        roots: Vec<RootKey>,
        /// `built-in` or `config`.
        key_source: &'static str,
    },
}

impl MarketplaceSettings {
    /// The index URL unless off.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Off => None,
            Self::Unconfigured { url, .. } | Self::Ready { url, .. } => Some(url),
        }
    }

    /// The root key ids when ready (`rootKeyIds`).
    #[must_use]
    pub fn root_ids(&self) -> HashSet<String> {
        match self {
            Self::Ready { roots, .. } => roots.iter().map(|r| r.key_id.clone()).collect(),
            _ => HashSet::new(),
        }
    }
}

/// `keysFileUrl`: `<origin>/keys.json`.
#[must_use]
pub fn keys_file_url(index_url: &str) -> Option<String> {
    let u = url::Url::parse(index_url).ok()?;
    let origin = u.origin();
    if !origin.is_tuple() {
        return None;
    }
    Some(format!("{}/keys.json", origin.ascii_serialization()))
}

fn read_slot(role: &'static str, key: &str) -> Result<RootKey, String> {
    if key.trim().is_empty() {
        return Err(format!("the {role} key is a placeholder"));
    }
    parse_public_key(key)
        .map(|k| RootKey {
            role,
            public_key: key.to_owned(),
            key_id: key_id(&k),
        })
        .map_err(|e| format!("the {role} key cannot be read ({})", e.0))
}

/// `marketplaceSettings(plugins.marketplace)`.
#[must_use]
pub fn marketplace_settings(value: Option<&Value>) -> MarketplaceSettings {
    if value == Some(&Value::Bool(false)) {
        return MarketplaceSettings::Off;
    }
    let over = value.and_then(Value::as_object);
    if over.and_then(|o| o.get("enabled")) == Some(&Value::Bool(false)) {
        return MarketplaceSettings::Off;
    }
    let url = over
        .and_then(|o| o.get("url"))
        .and_then(Value::as_str)
        .unwrap_or(MARKETPLACE_URL)
        .to_owned();
    let (slots, key_source): (Vec<(&'static str, String)>, _) = match over
        .and_then(|o| o.get("rootKeys"))
        .filter(|v| v.is_object())
    {
        Some(rk) => {
            let mut v = vec![("root", str_of(rk, "root").to_owned())];
            if let Some(b) = rk.get("rootBackup").and_then(Value::as_str) {
                v.push(("rootBackup", b.to_owned()));
            }
            (v, "config")
        }
        None => (
            vec![
                ("root", BUILT_IN_ROOT.to_owned()),
                ("rootBackup", BUILT_IN_ROOT_BACKUP.to_owned()),
            ],
            "built-in",
        ),
    };
    let mut roots = Vec::new();
    for (role, key) in slots {
        match read_slot(role, &key) {
            Ok(r) => roots.push(r),
            Err(reason) => return MarketplaceSettings::Unconfigured { url, reason },
        }
    }
    if roots
        .iter()
        .map(|r| &r.key_id)
        .collect::<HashSet<_>>()
        .len()
        != roots.len()
    {
        return MarketplaceSettings::Unconfigured {
            url,
            reason: "the root and backup root keys are the same key".into(),
        };
    }
    let Some(keys_url) = keys_file_url(&url) else {
        return MarketplaceSettings::Unconfigured {
            url,
            reason: "the marketplace URL cannot be read".into(),
        };
    };
    MarketplaceSettings::Ready {
        url,
        keys_url,
        roots,
        key_source,
    }
}

pub(crate) fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

// ── Revocation state (revocations.ts) ────────────────────────────────────────

/// A `plugin_revocations` row, as the state rules read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationRow {
    pub id: String,
    /// `package` or `key`.
    pub kind: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub key_id: Option<String>,
    pub reason: String,
    pub signed_by_key: String,
    pub cleared: bool,
}

/// `keySignerRevoked`: a key revocation whose root is revoked since (never a
/// key retiring itself, never a root's revocation).
#[must_use]
pub fn key_signer_revoked(
    row: &RevocationRow,
    revoked: &HashSet<String>,
    roots: &HashSet<String>,
) -> bool {
    row.kind == "key"
        && row
            .key_id
            .as_ref()
            .is_some_and(|k| k != &row.signed_by_key && !roots.contains(k))
        && revoked.contains(&row.signed_by_key)
}

/// Every uncleared key id revoked by a key row, plus `plugins.revokedKeys` (`anyRevoked`).
fn any_revoked(rows: &[RevocationRow], config: &[String]) -> HashSet<String> {
    config
        .iter()
        .cloned()
        .chain(
            rows.iter()
                .filter(|r| r.kind == "key" && !r.cleared)
                .filter_map(|r| r.key_id.clone()),
        )
        .collect()
}

/// `enforcedRevokedKeys` (= `revokedSigners`).
#[must_use]
pub fn revoked_signers(
    rows: &[RevocationRow],
    config: &[String],
    roots: &HashSet<String>,
) -> HashSet<String> {
    let any = any_revoked(rows, config);
    let mut out: HashSet<String> = config.iter().cloned().collect();
    for r in rows.iter().filter(|r| r.kind == "key" && !r.cleared) {
        if let Some(k) = &r.key_id
            && !key_signer_revoked(r, &any, roots)
        {
            out.insert(k.clone());
        }
    }
    out
}

/// `stateOf`: `(signerRevoked, enforced)`. `all` are the uncleared rows.
#[must_use]
pub fn state_of(
    row: &RevocationRow,
    signers: &HashSet<String>,
    all: &[RevocationRow],
    config: &[String],
    roots: &HashSet<String>,
) -> (bool, bool) {
    let signer_revoked = if row.kind == "package" {
        signers.contains(&row.signed_by_key)
    } else {
        key_signer_revoked(row, &any_revoked(all, config), roots)
    };
    (signer_revoked, !row.cleared && !signer_revoked)
}

// ── Listing text (listing-text.ts) ───────────────────────────────────────────

/// `INVISIBLE_RE` as a char test.
#[must_use]
pub fn is_invisible(c: char) -> bool {
    matches!(c as u32,
        0xAD | 0x61C | 0x115F | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E
        | 0x2060..=0x2064 | 0x2066..=0x2069 | 0x3164 | 0xFEFF | 0xE0000..=0xE007F)
}

/// `ANY_CONTROL_RE` as a char test.
#[must_use]
pub fn is_any_control(c: char) -> bool {
    matches!(c as u32, 0x00..=0x1F | 0x7F..=0x9F)
}

/// `CONTROL_RE`: controls other than tab, newline and carriage return.
#[must_use]
pub fn is_markdown_control(c: char) -> bool {
    is_any_control(c) && !matches!(c, '\t' | '\n' | '\r')
}

/// `safeText`: controls and invisible characters removed, at most `max` UTF-16 units.
#[must_use]
pub fn safe_text(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text
        .chars()
        .filter(|&c| !is_any_control(c) && !is_invisible(c))
    {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

/// `line(max)`: why a single-line field is refused, or `None`.
#[must_use]
pub fn line_problem(s: &str, max: usize) -> Option<&'static str> {
    if s.encode_utf16().count() > max {
        return Some("too long");
    }
    if s.chars().any(is_any_control) {
        return Some("no control characters");
    }
    s.chars()
        .any(is_invisible)
        .then_some("no bidirectional or invisible formatting characters")
}

static ISO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2}(\.\d{1,9})?)?(Z|[+-]\d{2}:\d{2})$")
        .unwrap_or_else(|e| unreachable!("{e}"))
});

/// `isoTime`: the instant (ms) of an ISO date-time with a zone.
#[must_use]
pub fn iso_time(s: &str) -> Option<i64> {
    if s.len() > 40 || !ISO_RE.is_match(s) {
        return None;
    }
    crate::trust::parse_not_after(s)
}

/// `lifetimeProblem`.
#[must_use]
pub fn lifetime_problem(generated_ms: i64, expires_ms: i64, max_days: i64) -> Option<String> {
    if expires_ms <= generated_ms {
        return Some("expires must be after generatedAt".into());
    }
    (expires_ms - generated_ms > max_days * 86_400_000).then(|| format!("expires is at most {max_days} days after generatedAt (a shorter life limits how long an old copy can be replayed)"))
}

/// ISO text of an instant, as `Date#toISOString`.
#[must_use]
pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// `foldForSearch`: lower case without diacritics.
#[must_use]
pub fn fold_for_search(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    use unicode_normalization::char::is_combining_mark;
    text.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

// ── Compatibility (marketplace.ts) ───────────────────────────────────────────

/// `compatibility(e, appVersion)`: `(ok, reason)`.
#[must_use]
pub fn compatibility(e: &IndexEntry, app_version: &str) -> (bool, Option<String>) {
    if let Some(problem) = e.api_version.as_deref().and_then(api_version_problem) {
        return (false, Some(problem));
    }
    if let Some(min) = &e.min_octipus
        && compare_versions(app_version, min).is_lt()
    {
        return (
            false,
            Some(format!(
                "Needs Octipus {min} or newer (this is {app_version})"
            )),
        );
    }
    if e.registry == MARKETPLACE_REGISTRY
        && e.permissions
            .as_ref()
            .is_some_and(|p| str_of(p, "runtime") == "in-process")
    {
        return (false, Some("The marketplace carries sandboxed packages only; an in-process plugin is a local install".into()));
    }
    (true, None)
}

/// `newestInstallable`.
#[must_use]
pub fn newest_installable<'a>(
    entries: &[&'a IndexEntry],
    revoked: &std::collections::HashMap<String, String>,
    app_version: &str,
) -> Option<&'a IndexEntry> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| compare_versions(&b.version, &a.version));
    sorted.into_iter().find(|e| {
        compatibility(e, app_version).0
            && !revoked.contains_key(&format!("{}@{}", e.name, e.version))
            && e.deprecated.is_none()
    })
}

/// `originSource`.
#[must_use]
pub fn origin_source(registry: &str) -> String {
    if registry == MARKETPLACE_REGISTRY {
        "marketplace".into()
    } else {
        format!("registry:{registry}")
    }
}

// ── Images (marketplace-assets.ts) ───────────────────────────────────────────

/// `sniffImage`.
#[must_use]
pub fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

// ── Keys files (marketplace-keys-format.ts) ──────────────────────────────────

/// `rootRevocationProblem`.
#[must_use]
pub fn root_revocation_problem(
    signer: &str,
    roots: &[RootKey],
    revoked: &[String],
) -> Option<String> {
    let role_of = |id: &str| roots.iter().find(|r| r.key_id == id).map(|r| r.role);
    let Some(signer_role) = role_of(signer) else {
        return Some(format!(
            "keys.json is signed by {signer}, which is not a root key"
        ));
    };
    for target in revoked {
        if target == signer {
            continue;
        }
        let Some(target_role) = role_of(target) else {
            continue;
        };
        if signer_role == "rootBackup" && target_role == "root" {
            continue;
        }
        return Some(format!(
            "keys.json signed by the {signer_role} key may not revoke the {target_role} key ({target}); the whole file is refused"
        ));
    }
    None
}

/// Sorted and without repeats (`sortedUnique`, by UTF-16 code units as JS `<`).
pub(crate) fn sorted_unique(items: &[String]) -> bool {
    items.windows(2).all(|w| {
        w[0].encode_utf16()
            .collect::<Vec<_>>()
            .lt(&w[1].encode_utf16().collect::<Vec<_>>())
    })
}

/// Distinct values in first-seen order.
pub(crate) fn dedup(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|x| seen.insert(x.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, key: Option<&str>, signer: &str) -> RevocationRow {
        RevocationRow {
            id: format!("{kind}-{key:?}-{signer}"),
            kind: kind.into(),
            name: (kind == "package").then(|| "p".into()),
            version: (kind == "package").then(|| "1.0.0".into()),
            key_id: key.map(str::to_owned),
            reason: String::new(),
            signed_by_key: signer.into(),
            cleared: false,
        }
    }

    #[test]
    fn built_in_marketplace_is_ready_with_two_roots() {
        let MarketplaceSettings::Ready {
            url,
            keys_url,
            roots,
            key_source,
        } = marketplace_settings(None)
        else {
            panic!("not ready");
        };
        assert_eq!(url, MARKETPLACE_URL);
        assert_eq!(keys_url, "https://plugins.octipus.cc/keys.json");
        assert_eq!(roots.len(), 2);
        assert_eq!(key_source, "built-in");
        assert_eq!(
            marketplace_settings(Some(&Value::Bool(false))),
            MarketplaceSettings::Off
        );
        assert_eq!(
            marketplace_settings(Some(&serde_json::json!({ "enabled": false }))),
            MarketplaceSettings::Off
        );
        let same = serde_json::json!({ "rootKeys": { "root": BUILT_IN_ROOT, "rootBackup": BUILT_IN_ROOT } });
        assert!(matches!(
            marketplace_settings(Some(&same)),
            MarketplaceSettings::Unconfigured { reason, .. } if reason == "the root and backup root keys are the same key"
        ));
        let bad = serde_json::json!({ "rootKeys": { "root": "" } });
        assert!(matches!(
            marketplace_settings(Some(&bad)),
            MarketplaceSettings::Unconfigured { reason, .. } if reason == "the root key is a placeholder"
        ));
    }

    #[test]
    fn revocation_state_follows_the_signer_rules() {
        let roots: HashSet<String> = ["root".to_owned()].into();
        // A key revocation signed by a root that the backup root revoked since lapses.
        let leaked = row("key", Some("k1"), "root");
        let root_revoked = row("key", Some("root"), "backup");
        let rows = vec![leaked.clone(), root_revoked.clone()];
        let any = any_revoked(&rows, &[]);
        // The root's own revocation never lapses.
        assert!(!key_signer_revoked(&root_revoked, &any, &roots));
        assert!(key_signer_revoked(&leaked, &any, &HashSet::new()));
        // A key retiring itself never lapses.
        let retire = row("key", Some("k2"), "k2");
        assert!(!key_signer_revoked(&retire, &["k2".into()].into(), &roots));
        // A package revocation by a revoked signer is not enforced.
        let pkg = row("package", None, "k1");
        let all = vec![row("key", Some("k1"), "root")];
        let signers = revoked_signers(&all, &[], &roots);
        assert_eq!(state_of(&pkg, &signers, &all, &[], &roots), (true, false));
        // plugins.revokedKeys counts too.
        let pkg2 = row("package", None, "cfg");
        let signers = revoked_signers(&[], &["cfg".into()], &roots);
        assert_eq!(
            state_of(&pkg2, &signers, &[], &["cfg".into()], &roots),
            (true, false)
        );
        // A cleared row is not enforced.
        let mut cleared = row("package", None, "ok");
        cleared.cleared = true;
        assert_eq!(
            state_of(&cleared, &HashSet::new(), &[], &[], &roots),
            (false, false)
        );
    }

    #[test]
    fn text_and_images() {
        assert_eq!(safe_text("a\u{202E}b\u{0007}c\u{E0041}", 500), "abc");
        assert_eq!(safe_text("abcdef", 3), "abc");
        assert_eq!(line_problem("ok", 5), None);
        assert!(line_problem("a\u{200B}", 5).is_some());
        assert_eq!(fold_for_search("Café"), "cafe");
        assert_eq!(sniff_image(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPxx"), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg"), None);
        assert_eq!(iso_time("2026-01-01T00:00:00Z"), Some(1_767_225_600_000));
        assert_eq!(iso_time("2026-01-01"), None);
        assert_eq!(iso(1_767_225_600_000), "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn root_rule() {
        let roots = vec![
            RootKey {
                role: "root",
                public_key: String::new(),
                key_id: "r".into(),
            },
            RootKey {
                role: "rootBackup",
                public_key: String::new(),
                key_id: "b".into(),
            },
        ];
        assert_eq!(root_revocation_problem("b", &roots, &["r".into()]), None);
        assert!(root_revocation_problem("r", &roots, &["b".into()]).is_some());
        assert_eq!(
            root_revocation_problem("r", &roots, &["r".into(), "k".into()]),
            None
        );
        assert!(root_revocation_problem("x", &roots, &[]).is_some());
    }
}
