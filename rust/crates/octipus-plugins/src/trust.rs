//! Which keys a host trusts and what a package's signature is worth to it
//! (Node's `signature.ts`: `trustedKeys`, `verifySignature`,
//! `readSignatureFile` with the sha256 of the bytes, `parseNotAfter`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::pack::SIGNATURE_FILE;
use crate::signing::{
    SignatureError, SignatureFile, key_id, parse_public_key, read_signature_file, sha256_hex,
    verify_content_hash,
};

/// A `plugins.trustedPublishers` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPublisher {
    pub name: String,
    pub public_key: String,
    #[serde(default)]
    pub not_after: Option<String>,
    #[serde(default)]
    pub revoked: bool,
}

/// What a signature check found (`SignatureCheck`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureCheck {
    Unsigned,
    Invalid(String),
    UnknownKey(String),
    /// `revoked` or `expired`: key id, publisher, detail.
    Untrusted {
        status: &'static str,
        key_id: String,
        publisher: Option<String>,
        detail: String,
    },
    Valid {
        publisher: String,
        key_id: String,
    },
}

struct KnownKey {
    name: String,
    key: Option<[u8; 32]>,
    untrusted: Option<(&'static str, String)>,
}

/// `parseNotAfter`: the instant (ms since the epoch) a `notAfter` names, or `None`.
#[must_use]
pub fn parse_not_after(value: &str) -> Option<i64> {
    let text = octipus_models::js::trim(value);
    let re =
        crate::zod::re(r"^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:\d{2}))?$");
    if !re.is_match(text) {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(&text[..10], "%Y-%m-%d").ok()?;
    if text.len() == 10 {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    // `new Date` reads HH:MM without seconds too.
    let full = if text[11..].len() >= 5 && text.as_bytes().get(16) != Some(&b':') {
        format!("{}:00{}", &text[..16], &text[16..])
    } else {
        text.to_owned()
    };
    chrono::DateTime::parse_from_rfc3339(&full)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// `trustedKeys`: the known keys by key id (a revocation or expiry wins over a trusting duplicate).
fn trusted_keys(
    publishers: &[TrustedPublisher],
    revoked_keys: &[String],
    now_ms: i64,
) -> BTreeMap<String, KnownKey> {
    let revoked: HashSet<&str> = revoked_keys.iter().map(String::as_str).collect();
    let mut keys: BTreeMap<String, KnownKey> = BTreeMap::new();
    for p in publishers {
        let Ok(key) = parse_public_key(&p.public_key) else {
            continue;
        };
        let id = key_id(&key);
        let untrusted = if p.revoked || revoked.contains(id.as_str()) {
            Some((
                "revoked",
                format!("the key of {} ({id}) is revoked", p.name),
            ))
        } else if let Some(text) = &p.not_after {
            match parse_not_after(text) {
                None => Some((
                    "expired",
                    format!(
                        "the key of {} ({id}) has an unreadable notAfter (\"{text}\")",
                        p.name
                    ),
                )),
                Some(until) if now_ms > until => {
                    let at = chrono::DateTime::from_timestamp_millis(until)
                        .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
                        .unwrap_or_default();
                    Some((
                        "expired",
                        format!("the key of {} ({id}) expired at {at}", p.name),
                    ))
                }
                Some(_) => None,
            }
        } else {
            None
        };
        let replace = keys
            .get(&id)
            .is_none_or(|k| k.untrusted.is_none() && untrusted.is_some());
        if replace {
            keys.insert(
                id,
                KnownKey {
                    name: p.name.clone(),
                    key: Some(key),
                    untrusted,
                },
            );
        }
    }
    for id in revoked {
        keys.entry(id.to_owned()).or_insert_with(|| KnownKey {
            name: id.to_owned(),
            key: None,
            untrusted: Some(("revoked", format!("the key {id} is in plugins.revokedKeys"))),
        });
    }
    keys
}

/// `verifySignature` against `trustedKeys(publishers, { revokedKeys })` now.
#[must_use]
pub fn verify(
    content_hash: &str,
    sig: Option<&SignatureFile>,
    publishers: &[TrustedPublisher],
    revoked_keys: &[String],
) -> SignatureCheck {
    verify_message(
        sig,
        publishers,
        revoked_keys,
        "the package content",
        |key, sig| verify_content_hash(content_hash, sig, key),
    )
}

/// `verifyMessage(msg, sig, trustedKeys(publishers, { revokedKeys }), what)`:
/// `check` verifies the signature over the message with a key.
#[must_use]
pub fn verify_message(
    sig: Option<&SignatureFile>,
    publishers: &[TrustedPublisher],
    revoked_keys: &[String],
    what: &str,
    check: impl Fn(&[u8; 32], &SignatureFile) -> bool,
) -> SignatureCheck {
    let Some(sig) = sig else {
        return SignatureCheck::Unsigned;
    };
    let keys = trusted_keys(
        publishers,
        revoked_keys,
        chrono::Utc::now().timestamp_millis(),
    );
    let Some(known) = keys.get(&sig.key_id) else {
        return SignatureCheck::UnknownKey(sig.key_id.clone());
    };
    let Some(key) = known.key else {
        let detail = known.untrusted.as_ref().map_or_else(
            || format!("the key {} is revoked", sig.key_id),
            |u| u.1.clone(),
        );
        return SignatureCheck::Untrusted {
            status: "revoked",
            key_id: sig.key_id.clone(),
            publisher: None,
            detail,
        };
    };
    if !check(&key, sig) {
        return SignatureCheck::Invalid(format!(
            "The signature by {} ({}) does not match {what}",
            known.name, sig.key_id
        ));
    }
    match &known.untrusted {
        Some((status, detail)) => SignatureCheck::Untrusted {
            status,
            key_id: sig.key_id.clone(),
            publisher: Some(known.name.clone()),
            detail: detail.clone(),
        },
        None => SignatureCheck::Valid {
            publisher: known.name.clone(),
            key_id: sig.key_id.clone(),
        },
    }
}

/// Whether `trustedKeys(publishers, { revokedKeys })` trusts `key_id` (known, neither revoked nor expired).
#[must_use]
pub fn trusts(publishers: &[TrustedPublisher], revoked_keys: &[String], key_id: &str) -> bool {
    trusted_keys(
        publishers,
        revoked_keys,
        chrono::Utc::now().timestamp_millis(),
    )
    .get(key_id)
    .is_some_and(|k| k.key.is_some() && k.untrusted.is_none())
}

/// `readSignatureFile` with the `sha256:<hex>` of its bytes (pinned on the row).
///
/// # Errors
/// What Node's `SignatureError` says: a link, not a regular file, too large, not canonical.
pub fn signature_on_disk(dir: &Path) -> Result<Option<(SignatureFile, String)>, SignatureError> {
    let Some(file) = read_signature_file(dir)? else {
        return Ok(None);
    };
    // ponytail: read twice (parse, then hash); a writer racing the two reads makes the pin mismatch, which refuses safely.
    let bytes =
        std::fs::read(dir.join(SIGNATURE_FILE)).map_err(|e| SignatureError(e.to_string()))?;
    Ok(Some((file, format!("sha256:{}", sha256_hex(&bytes)))))
}

/// The `signature` of a package view (`PluginSignatureStatus`).
#[must_use]
pub fn status_view(check: &SignatureCheck) -> Value {
    match check {
        SignatureCheck::Valid { publisher, key_id } => {
            json!({ "status": "valid", "keyId": key_id, "publisher": publisher, "detail": format!("Signed by {publisher}") })
        }
        SignatureCheck::Unsigned => {
            json!({ "status": "unsigned", "keyId": null, "publisher": null, "detail": "Not signed" })
        }
        SignatureCheck::UnknownKey(id) => {
            json!({ "status": "unknown_key", "keyId": id, "publisher": null, "detail": format!("Signed by a key not in plugins.trustedPublishers ({id})") })
        }
        SignatureCheck::Untrusted {
            status,
            key_id,
            publisher,
            detail,
        } => {
            json!({ "status": status, "keyId": key_id, "publisher": publisher, "detail": format!("Signed, but {detail}") })
        }
        SignatureCheck::Invalid(reason) => {
            json!({ "status": "invalid", "keyId": null, "publisher": null, "detail": reason })
        }
    }
}

/// `signatureShortfall`: why a check does not give a trusted signature.
#[must_use]
pub fn shortfall(name: &str, check: &SignatureCheck) -> String {
    match check {
        SignatureCheck::Unsigned => format!("{name} is not signed (no {SIGNATURE_FILE})"),
        SignatureCheck::UnknownKey(id) => {
            format!("{name} is signed by a key that is not in plugins.trustedPublishers ({id})")
        }
        SignatureCheck::Untrusted {
            status: "revoked",
            detail,
            ..
        } => format!("{name} is signed by a revoked key: {detail}"),
        SignatureCheck::Untrusted { detail, .. } => {
            format!("{name} is signed by an expired key: {detail}")
        }
        SignatureCheck::Invalid(reason) => format!("The signature of {name} is invalid: {reason}"),
        SignatureCheck::Valid { publisher, .. } => format!("{name} is signed by {publisher}"),
    }
}

/// Key ids of `trustedPublishers` entries marked `revoked` (`configRevokedKeyIds`).
#[must_use]
pub fn config_revoked_key_ids(publishers: &[TrustedPublisher]) -> Vec<String> {
    publishers
        .iter()
        .filter(|p| p.revoked)
        .filter_map(|p| parse_public_key(&p.public_key).ok())
        .map(|k| key_id(&k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_after_reads_like_new_date() {
        assert_eq!(parse_not_after("2027-01-01"), Some(1_798_761_600_000));
        assert_eq!(parse_not_after("2027-02-30"), None);
        assert_eq!(
            parse_not_after("2027-01-01T00:00Z"),
            Some(1_798_761_600_000)
        );
        assert_eq!(parse_not_after("soon"), None);
    }
}
