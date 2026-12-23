//! The marketplace keys file (`marketplace-keys-format.ts`) and the signature
//! checks of keys files and registry indexes (`verifyMarketplaceKeys`,
//! `verifyRegistryIndex` in `signature.ts`).

use std::collections::HashSet;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    MARKETPLACE_PUBLISHER, RootKey, iso, iso_time, lifetime_problem, line_problem, safe_text,
};
use crate::signing::{
    SignatureError, SignatureFile, key_id, parse_public_key, parse_signature_file,
    verify_registry_index,
};
use crate::trust::{SignatureCheck, TrustedPublisher, parse_not_after, trusts, verify_message};

/// `MAX_KEYS_FILE_LIFETIME_DAYS`.
pub const MAX_KEYS_FILE_LIFETIME_DAYS: i64 = 90;
const KEYS_PREFIX: &str = "octipus-marketplace-keys/v1\n";

/// `KeysFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysFile {
    pub version: i64,
    /// ms since the epoch.
    pub generated_at: i64,
    pub expires: i64,
    /// `(keyId, publicKey, notAfter)`.
    pub signing_keys: Vec<(String, String, Option<String>)>,
    /// `(keyId, reason)`.
    pub revoked_keys: Vec<(String, String)>,
}

fn is_key_id(s: &str) -> bool {
    s.len() <= 80
        && s.strip_prefix("ed25519:").is_some_and(|h| {
            h.len() == 64
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// `parseKeysFile`: the content checked (its signature separately); roots are never signing keys.
///
/// # Errors
/// Node's `KeysFileError` message.
#[allow(clippy::too_many_lines, clippy::implicit_hasher)] // the keys file schema, field by field
pub fn parse_keys_file(bytes: &[u8], root_ids: &HashSet<String>) -> Result<KeysFile, String> {
    let json: Value =
        serde_json::from_slice(bytes).map_err(|_| "keys.json is not valid JSON".to_owned())?;
    let schema_err =
        |what: &str| safe_text(&format!("keys.json does not fit its schema: {what}"), 500);
    let o = json
        .as_object()
        .ok_or_else(|| schema_err("value: Expected object"))?;
    if let Some(k) = o.keys().find(|k| {
        ![
            "schema",
            "version",
            "generatedAt",
            "expires",
            "signingKeys",
            "revokedKeys",
        ]
        .contains(&k.as_str())
    }) {
        return Err(schema_err(&format!(
            "value: Unrecognized key(s) in object: '{k}'"
        )));
    }
    if o.get("schema") != Some(&Value::from(1)) {
        return Err(schema_err("schema: Invalid literal value, expected 1"));
    }
    let version = o
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| (1..=2_147_483_647).contains(v))
        .ok_or_else(|| schema_err("version: Invalid"))?;
    let time = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .and_then(iso_time)
            .ok_or_else(|| schema_err(&format!("{k}: an ISO date-time with a zone")))
    };
    let generated_at = time("generatedAt")?;
    let expires = time("expires")?;
    let list = |k: &str, max: usize| {
        o.get(k)
            .and_then(Value::as_array)
            .filter(|a| a.len() <= max)
            .ok_or_else(|| schema_err(&format!("{k}: Invalid")))
    };
    let mut signing_keys = Vec::new();
    for (i, k) in list("signingKeys", 20)?.iter().enumerate() {
        let bad = || schema_err(&format!("signingKeys.{i}: Invalid"));
        let k = k
            .as_object()
            .filter(|k| {
                k.keys()
                    .all(|x| ["keyId", "publicKey", "notAfter"].contains(&x.as_str()))
            })
            .ok_or_else(bad)?;
        let id = k
            .get("keyId")
            .and_then(Value::as_str)
            .filter(|x| is_key_id(x))
            .ok_or_else(bad)?;
        let pk = k
            .get("publicKey")
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty() && x.len() <= 2000)
            .ok_or_else(bad)?;
        let not_after = match k.get("notAfter") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.len() <= 40 && parse_not_after(s).is_some() => {
                Some(s.clone())
            }
            _ => return Err(bad()),
        };
        signing_keys.push((id.to_owned(), pk.to_owned(), not_after));
    }
    let mut revoked_keys = Vec::new();
    for (i, k) in list("revokedKeys", 1000)?.iter().enumerate() {
        let bad = || schema_err(&format!("revokedKeys.{i}: Invalid"));
        let k = k
            .as_object()
            .filter(|k| k.keys().all(|x| x == "keyId" || x == "reason"))
            .ok_or_else(bad)?;
        let id = k
            .get("keyId")
            .and_then(Value::as_str)
            .filter(|x| is_key_id(x))
            .ok_or_else(bad)?;
        let reason = match k.get("reason") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) if line_problem(s, 500).is_none() => s.clone(),
            _ => return Err(bad()),
        };
        revoked_keys.push((id.to_owned(), reason));
    }
    if let Some(p) = lifetime_problem(generated_at, expires, MAX_KEYS_FILE_LIFETIME_DAYS) {
        return Err(schema_err(&format!("expires: {p}")));
    }
    let mut seen = HashSet::new();
    for (listed, pk, _) in &signing_keys {
        let id = parse_public_key(pk).map(|k| key_id(&k)).map_err(|e| {
            format!(
                "keys.json: the signing key {listed} cannot be read ({})",
                e.0
            )
        })?;
        if &id != listed {
            return Err(format!(
                "keys.json: the signing key listed as {listed} is {id}"
            ));
        }
        if root_ids.contains(&id) {
            return Err(format!(
                "keys.json lists a root key ({id}) as a signing key; root keys never sign packages or indexes"
            ));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("keys.json lists the signing key {id} twice"));
        }
    }
    Ok(KeysFile {
        version,
        generated_at,
        expires,
        signing_keys,
        revoked_keys,
    })
}

/// `keysFileExpired`.
#[must_use]
pub fn keys_file_expired(file: &KeysFile, now_ms: i64) -> Option<String> {
    (file.expires <= now_ms).then(|| format!("keys.json version {} expired at {}; refused (the marketplace must publish a fresh one)", file.version, iso(file.expires)))
}

/// `signingPublishers`: listed, not revoked (now, or by the file), with their `notAfter`.
#[must_use]
pub fn signing_publishers(file: &KeysFile, revoked: &[String]) -> Vec<TrustedPublisher> {
    let out: HashSet<&str> = revoked
        .iter()
        .map(String::as_str)
        .chain(file.revoked_keys.iter().map(|k| k.0.as_str()))
        .collect();
    file.signing_keys
        .iter()
        .filter(|k| !out.contains(k.0.as_str()))
        .map(|(_, pk, na)| TrustedPublisher {
            name: MARKETPLACE_PUBLISHER.into(),
            public_key: pk.clone(),
            not_after: na.clone(),
            revoked: false,
        })
        .collect()
}

/// The roots as publisher entries (`rootPublishers`).
#[must_use]
pub fn root_publishers(roots: &[RootKey]) -> Vec<TrustedPublisher> {
    roots
        .iter()
        .map(|r| TrustedPublisher {
            name: format!("{MARKETPLACE_PUBLISHER} ({})", r.role),
            public_key: r.public_key.clone(),
            not_after: None,
            revoked: false,
        })
        .collect()
}

fn keys_message(bytes: &[u8]) -> Vec<u8> {
    format!("{KEYS_PREFIX}sha256:{}", hex(&Sha256::digest(bytes))).into_bytes()
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        use std::fmt::Write as _;
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn verify_raw(key: &[u8; 32], msg: &[u8], sig: &SignatureFile) -> bool {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(&sig.signature)
        .is_ok_and(|b| {
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
                .verify(msg, &b)
                .is_ok()
        })
}

fn parsed(text: &str, what: &str) -> Result<SignatureFile, SignatureCheck> {
    parse_signature_file(text, what).map_err(|SignatureError(r)| SignatureCheck::Invalid(r))
}

/// `verifyMarketplaceKeys(bytes, signatureText, roots, { revokedKeys })`.
#[must_use]
pub fn verify_marketplace_keys(
    bytes: &[u8],
    signature: Option<&str>,
    roots: &[TrustedPublisher],
    revoked: &[String],
) -> SignatureCheck {
    let Some(text) = signature else {
        return SignatureCheck::Unsigned;
    };
    let sig = match parsed(text, "The keys file signature (keys.json.sig)") {
        Ok(s) => s,
        Err(c) => return c,
    };
    let msg = keys_message(bytes);
    verify_message(
        Some(&sig),
        roots,
        revoked,
        "the marketplace keys file",
        |k, s| verify_raw(k, &msg, s),
    )
}

/// `signMarketplaceKeys`: the contents of `keys.json.sig`, signed by a root key.
#[must_use]
pub fn sign_marketplace_keys(bytes: &[u8], key: &crate::signing::SigningKey) -> SignatureFile {
    key.sign(&keys_message(bytes))
}

/// `octi plugin sign-keys`: check `file` as a host reads it (the schema, no
/// root among the signing keys: `key` and `other_roots`, not expired at
/// `now_ms`), then write `<file>.sig` over the bytes checked.
/// `(signature file, sha256:<hex of the file>, root key id)`.
///
/// # Errors
/// The file cannot be read, a host would refuse it, or the signature cannot be written.
#[allow(clippy::implicit_hasher)]
pub fn sign_keys_file(
    file: &std::path::Path,
    key: &crate::signing::SigningKey,
    other_roots: &HashSet<String>,
    now_ms: i64,
) -> Result<(std::path::PathBuf, String, String), SignatureError> {
    let bytes =
        std::fs::read(file).map_err(|e| SignatureError(format!("{}: {e}", file.display())))?;
    let mut roots = other_roots.clone();
    roots.insert(key.key_id());
    let parsed = parse_keys_file(&bytes, &roots).map_err(SignatureError)?;
    if let Some(expired) = keys_file_expired(&parsed, now_ms) {
        return Err(SignatureError(expired));
    }
    crate::signing::write_detached(file, &bytes, sign_marketplace_keys(&bytes, key))
}

/// `verifyRegistryIndex(bytes, signatureText, publisher, publishers, …, { revokedKeys })`.
#[must_use]
pub fn verify_index(
    bytes: &[u8],
    signature: Option<&str>,
    publisher: &str,
    publishers: &[TrustedPublisher],
    revoked: &[String],
) -> SignatureCheck {
    let Some(text) = signature else {
        return SignatureCheck::Unsigned;
    };
    let sig = match parsed(text, "The index signature (.sig)") {
        Ok(s) => s,
        Err(c) => return c,
    };
    let check = verify_message(
        Some(&sig),
        publishers,
        revoked,
        "the registry index",
        |k, s| verify_registry_index(bytes, s, k),
    );
    let SignatureCheck::Valid { key_id, .. } = check else {
        return check;
    };
    let own: Vec<TrustedPublisher> = publishers
        .iter()
        .filter(|p| p.name == publisher)
        .cloned()
        .collect();
    if !trusts(&own, revoked, &key_id) {
        return SignatureCheck::UnknownKey(key_id);
    }
    SignatureCheck::Valid {
        publisher: publisher.to_owned(),
        key_id,
    }
}

/// `indexSignatureShortfall`.
#[must_use]
pub fn index_signature_shortfall(
    publisher: &str,
    marketplace_keys: bool,
    sig_url: &str,
    check: &SignatureCheck,
) -> String {
    let who = format!("publisher {publisher}");
    let wher = if marketplace_keys {
        "the marketplace keys"
    } else {
        "plugins.trustedPublishers"
    };
    match check {
        SignatureCheck::Unsigned => format!(
            "The index is not signed ({sig_url} missing), and the registry requires a signature by {who}"
        ),
        SignatureCheck::UnknownKey(k) => {
            format!("The index is signed by {k}, which is not a key of {who} in {wher}")
        }
        SignatureCheck::Untrusted { detail, .. } => {
            format!("The index signature does not count: {detail}")
        }
        SignatureCheck::Invalid(r) => format!("The index signature is not valid: {r}"),
        SignatureCheck::Valid { .. } => String::new(),
    }
}

/// `verifyKeysFile`'s refusal text for a check that is not valid.
#[must_use]
pub fn keys_shortfall(check: &SignatureCheck) -> String {
    match check {
        SignatureCheck::Unsigned => "keys.json is not signed (keys.json.sig missing)".into(),
        SignatureCheck::Invalid(r) => format!("the keys.json signature is not valid: {r}"),
        SignatureCheck::UnknownKey(k) => {
            format!("keys.json is signed by {k}, which is not a root key of this build")
        }
        SignatureCheck::Untrusted { detail, .. } => {
            format!("the keys.json signature does not count: {detail}")
        }
        SignatureCheck::Valid { .. } => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing::{generate_signing_key, serialize_signature, sign_registry_index};

    fn key() -> crate::signing::SigningKey {
        let (pem, _, _) = generate_signing_key(None).unwrap();
        crate::signing::read_private_key(&pem, None).unwrap()
    }

    fn pem(k: &crate::signing::SigningKey) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(k.public_key())
    }

    #[test]
    fn index_signature_needs_the_publishers_own_key() {
        let k = key();
        let bytes = br#"{"packages":[]}"#;
        let sig = serialize_signature(&sign_registry_index(bytes, &k));
        let mine = vec![TrustedPublisher {
            name: "Acme".into(),
            public_key: pem(&k),
            not_after: None,
            revoked: false,
        }];
        assert!(matches!(
            verify_index(bytes, Some(&sig), "Acme", &mine, &[]),
            SignatureCheck::Valid { .. }
        ));
        assert!(matches!(
            verify_index(bytes, Some(&sig), "Other", &mine, &[]),
            SignatureCheck::UnknownKey(_)
        ));
        assert!(matches!(
            verify_index(b"tampered", Some(&sig), "Acme", &mine, &[]),
            SignatureCheck::Invalid(_)
        ));
        assert!(matches!(
            verify_index(bytes, Some(&sig), "Acme", &mine, &[k.key_id()]),
            SignatureCheck::Untrusted {
                status: "revoked",
                ..
            }
        ));
        assert_eq!(
            verify_index(bytes, None, "Acme", &mine, &[]),
            SignatureCheck::Unsigned
        );
    }

    #[test]
    fn keys_file_is_parsed_and_signed_by_a_root() {
        let root = key();
        let signer = key();
        let body = serde_json::json!({
            "schema": 1, "version": 3, "generatedAt": "2026-12-01T00:00:00Z", "expires": "2027-01-15T00:00:00Z",
            "signingKeys": [{ "keyId": signer.key_id(), "publicKey": pem(&signer) }],
            "revokedKeys": [{ "keyId": format!("ed25519:{}", "d".repeat(64)), "reason": "leak" }],
        })
        .to_string();
        let file = parse_keys_file(body.as_bytes(), &HashSet::new()).unwrap();
        assert_eq!(file.version, 3);
        assert_eq!(signing_publishers(&file, &[]).len(), 1);
        assert_eq!(signing_publishers(&file, &[signer.key_id()]).len(), 0);
        assert!(keys_file_expired(&file, 1_900_000_000_000).is_some());
        // A root as a signing key is refused.
        let roots: HashSet<String> = [signer.key_id()].into();
        assert!(
            parse_keys_file(body.as_bytes(), &roots)
                .unwrap_err()
                .contains("lists a root key")
        );
        // Signed by the root over the keys domain prefix.
        let sig = root.sign(&keys_message(body.as_bytes()));
        let text = serialize_signature(&sig);
        let ring_ = root_publishers(&[RootKey {
            role: "root",
            public_key: pem(&root),
            key_id: root.key_id(),
        }]);
        assert!(matches!(
            verify_marketplace_keys(body.as_bytes(), Some(&text), &ring_, &[]),
            SignatureCheck::Valid { .. }
        ));
        // An index signature is never a keys signature.
        let idx = serialize_signature(&sign_registry_index(body.as_bytes(), &root));
        assert!(matches!(
            verify_marketplace_keys(body.as_bytes(), Some(&idx), &ring_, &[]),
            SignatureCheck::Invalid(_)
        ));
        let long = body.replace("2027-01-15", "2027-06-15");
        assert!(
            parse_keys_file(long.as_bytes(), &HashSet::new())
                .unwrap_err()
                .contains("expires")
        );
    }
}
