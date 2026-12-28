use std::collections::HashSet;
use std::time::Duration;

use octipus_plugins::remote::{GuardedFetch, download_https};
use octipus_plugins::signing::{SignatureFile, verify_skill_bundle};
use octipus_plugins::trust::{SignatureCheck, TrustedPublisher, verify_message};
use serde_json::{Map, Value, json};

use super::{
    FORMAT, Import, LISTS, MAX_BUNDLE_BYTES, MAX_BUNDLE_SKILLS, Refusal, content_hash, name_key,
    validate_skill,
};
use crate::AppState;
use crate::pipeline::Failure;

const FIELDS: [&str; 9] = [
    "name",
    "category",
    "description",
    "content",
    "examplePrompt",
    "principles",
    "bestPractices",
    "antiPatterns",
    "frameworks",
];
const IGNORE: &str =
    "ids, owners, trust flags, triggers, tool grants and usage data are never installed";

pub(super) fn is_hash(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(super) fn parse(text: &str) -> Result<Import, Refusal> {
    if text.len() > MAX_BUNDLE_BYTES {
        return Err(Refusal::bad(format!(
            "The bundle is {} bytes; at most {MAX_BUNDLE_BYTES} are read",
            text.len()
        )));
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|error| Refusal::bad(format!("The bundle is not valid JSON: {error}")))?;
    let doc = value
        .as_object()
        .ok_or_else(|| Refusal::bad("Not a skill bundle or an export of skills"))?;
    let import = if doc.contains_key("format") {
        current(doc)?
    } else {
        legacy(&value, doc)?
    };
    let mut names = HashSet::new();
    for skill in &import.skills {
        let name = skill["name"].as_str().unwrap_or_default();
        if !names.insert(name_key(name)) {
            return Err(Refusal::bad(format!(
                "The bundle names \"{name}\" twice; skill names in a bundle are unique"
            )));
        }
    }
    if import.source == "bundle" && doc["contentHash"] != import.hash {
        return Err(Refusal::bad(format!(
            "The bundle's skills hash to {}, not to its contentHash {}: it was changed after it was exported; not imported",
            import.hash,
            doc["contentHash"].as_str().unwrap_or_default()
        )));
    }
    Ok(import)
}

pub(super) async fn download(url: &str) -> Result<Import, Refusal> {
    let body = download_https(
        &GuardedFetch,
        url,
        MAX_BUNDLE_BYTES as u64,
        Duration::from_secs(15),
        false,
    )
    .await
    .map_err(Refusal::bad)?;
    let mut import = downloaded_bundle(&body)?;
    import.source = "url";
    import.url = Some(url.to_owned());
    Ok(import)
}

pub(super) fn downloaded_bundle(body: &[u8]) -> Result<Import, Refusal> {
    let import = parse(&String::from_utf8_lossy(body))?;
    if import.source != "bundle" {
        return Err(Refusal::bad(
            "Not a valid skill bundle: format: Invalid input: expected \"octipus-skill-bundle\"",
        ));
    }
    Ok(import)
}

fn current(doc: &Map<String, Value>) -> Result<Import, Refusal> {
    let invalid = |message: &str| Refusal::bad(format!("Not a valid skill bundle: {message}"));
    if doc.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(invalid(
            "format: Invalid input: expected \"octipus-skill-bundle\"",
        ));
    }
    let version = doc.get("version").and_then(Value::as_f64);
    if version != Some(1.0) {
        let message = version.map_or_else(
            || "version: Invalid input: expected number".to_owned(),
            |number| if number > 1.0 {
                format!("version: bundle version {number} is newer than this Octipus reads (1); upgrade Octipus to import it")
            } else {
                format!("version: unsupported bundle version {number} (this Octipus reads 1)")
            },
        );
        return Err(invalid(&message));
    }
    let records = doc
        .get("skills")
        .and_then(Value::as_array)
        .filter(|skills| (1..=MAX_BUNDLE_SKILLS).contains(&skills.len()))
        .ok_or_else(|| invalid("skills: Expected an array of 1 to 50 skills"))?;
    let skills = records
        .iter()
        .enumerate()
        .map(|(index, skill)| {
            let place = format!("skills[{index}]");
            validate_skill(skill, &place).map_err(|refusal| {
                let prefix = format!("Not a valid skill ({place}): ");
                let issues = refusal.1.strip_prefix(&prefix).unwrap_or(&refusal.1);
                invalid(&format!("{place}.{issues}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !doc
        .get("contentHash")
        .and_then(Value::as_str)
        .is_some_and(|hash| is_hash(hash, "sha256:"))
    {
        return Err(invalid("contentHash: must be sha256:<64 lowercase hex>"));
    }
    let signature = match doc.get("signature") {
        Some(Value::Null) => None,
        value => Some(
            value
                .and_then(parse_signature)
                .ok_or_else(|| invalid("signature: expected an Ed25519 signature or null"))?,
        ),
    };
    let extras = unknown_fields(
        doc,
        &["format", "version", "skills", "contentHash", "signature"],
    );
    if !extras.is_empty() {
        return Err(invalid(&format!(
            "bundle: {} not accepted — unknown field",
            extras.join(", ")
        )));
    }
    Ok(Import {
        hash: content_hash(&skills),
        skills,
        warnings: vec![],
        source: "bundle",
        signature,
        url: None,
        registry: None,
    })
}

fn parse_signature(value: &Value) -> Option<SignatureFile> {
    let fields = value.as_object()?;
    let key_id = fields.get("keyId")?.as_str()?;
    let signature = fields.get("signature")?.as_str()?;
    let base64 = signature.strip_suffix("==")?;
    if fields.len() != 3
        || fields.get("alg")?.as_str()? != "ed25519"
        || !is_hash(key_id, "ed25519:")
        || base64.len() != 86
        || !base64
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    {
        return None;
    }
    Some(SignatureFile {
        key_id: key_id.to_owned(),
        signature: signature.to_owned(),
    })
}

fn unknown_fields(doc: &Map<String, Value>, allowed: &[&str]) -> Vec<String> {
    doc.keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .map(|key| format!("\"{key}\""))
        .collect()
}

fn legacy(value: &Value, doc: &Map<String, Value>) -> Result<Import, Refusal> {
    let multiple = doc.get("skills").and_then(Value::as_array);
    let records = multiple.map_or(std::slice::from_ref(value), Vec::as_slice);
    if records.len() > MAX_BUNDLE_SKILLS {
        return Err(Refusal::bad(format!(
            "At most {MAX_BUNDLE_SKILLS} skills are imported at once; this has {}",
            records.len()
        )));
    }
    if records.is_empty() {
        return Err(Refusal::bad("There is no skill in it"));
    }
    let mut dropped = multiple.map_or_else(Vec::new, |_| unknown_fields(doc, &["skills"]));
    let mut skills = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let record = record
            .as_object()
            .ok_or_else(|| Refusal::bad(format!("skills[{index}] is not a skill")))?;
        for field in unknown_fields(record, &FIELDS) {
            if !dropped.contains(&field) {
                dropped.push(field);
            }
        }
        let mut skill: Map<String, Value> = FIELDS
            .iter()
            .filter_map(|&key| record.get(key).map(|v| (key.to_owned(), v.clone())))
            .collect();
        for (key, default) in [("category", json!("general")), ("content", json!(""))]
            .into_iter()
            .chain(LISTS.into_iter().map(|key| (key, json!([]))))
        {
            if skill.get(key).is_none_or(Value::is_null) {
                skill.insert(key.into(), default);
            }
        }
        let place = multiple.map_or_else(|| "the skill".to_owned(), |_| format!("skills[{index}]"));
        skills.push(validate_skill(&Value::Object(skill), &place)?);
    }
    let mut warnings = vec![
        "An export from before skill bundles: it has no content hash or signature, so it imports as unsigned".to_owned(),
    ];
    if !dropped.is_empty() {
        warnings.push(format!(
            "Not imported: {} — an import keeps only {}; {IGNORE}",
            dropped.join(", "),
            FIELDS.join(", ")
        ));
    }
    Ok(Import {
        hash: content_hash(&skills),
        skills,
        warnings,
        source: "legacy_export",
        signature: None,
        url: None,
        registry: None,
    })
}

pub(super) struct Trust {
    pub(super) view: Value,
    pub(super) refusal: Option<String>,
    pub(super) warning: Option<String>,
}

pub(super) async fn trust(state: &AppState, import: &Import) -> Result<Trust, Failure> {
    let settings = super::settings(state).await?;
    let service = &settings.service;
    let require_signature = service
        .get("plugins.requireSignature")
        .and_then(Value::as_bool)
        == Some(true);
    let (publishers, revoked) = publisher_policy(service);
    let mut check = verify_message(
        import.signature.as_ref(),
        &publishers,
        &revoked,
        "the skill bundle",
        |key, signature| verify_skill_bundle(&import.hash, signature, key),
    );
    if let Some(registry) = &import.registry
        && let SignatureCheck::Valid { publisher, key_id } = &check
        && !registry.config.publishers.contains(publisher)
    {
        check = SignatureCheck::UnknownKey(key_id.clone());
    }
    Ok(trust_view(
        check,
        require_signature,
        import.url.is_some(),
        import.registry.as_ref(),
    ))
}

pub(super) fn publisher_policy(
    service: &std::collections::HashMap<String, Value>,
) -> (Vec<TrustedPublisher>, Vec<String>) {
    let publishers = service
        .get("plugins.trustedPublishers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .collect();
    let revoked = service
        .get("plugins.revokedKeys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    (publishers, revoked)
}

fn trust_view(
    check: SignatureCheck,
    required: bool,
    downloaded: bool,
    registry: Option<&super::registry::Source>,
) -> Trust {
    let (status, publisher, key_id, mut detail, refused) = match check {
        SignatureCheck::Valid { publisher, key_id } => {
            let detail = format!("Signed by {publisher}");
            ("valid", Some(publisher), Some(key_id), detail, None)
        }
        SignatureCheck::Unsigned => ("unsigned", None, None, "Not signed".to_owned(), None),
        SignatureCheck::UnknownKey(key_id) => {
            let detail = format!("Signed by a key not in plugins.trustedPublishers ({key_id})");
            ("unknown_key", None, Some(key_id), detail, None)
        }
        SignatureCheck::Invalid(reason) => {
            let refused = format!("The bundle's signature is invalid: {reason}; not imported");
            ("invalid", None, None, reason, Some(refused))
        }
        SignatureCheck::Untrusted {
            status,
            key_id,
            publisher,
            detail,
        } => {
            let refused = (status == "revoked")
                .then(|| format!("The bundle is signed by a revoked key: {detail}; not imported"));
            (
                status,
                publisher,
                Some(key_id),
                format!("Signed, but {detail}"),
                refused,
            )
        }
    };
    if status == "unknown_key"
        && let Some(registry) = registry
    {
        let publishers = registry.config.publishers.join(", ");
        let publishers = if publishers.is_empty() {
            "none listed"
        } else {
            &publishers
        };
        let key = key_id.as_deref().unwrap_or_default();
        detail = format!(
            "Signed by a key that is not one of this registry's publishers ({publishers}): {key}"
        );
    }
    let refusal = refused.or_else(|| {
        if status == "valid" {
            None
        } else if downloaded {
            let source = registry.map_or_else(|| "a URL".to_owned(), |reg| format!("the registry {}", reg.config.name));
            Some(format!("{detail}; a bundle fetched from {source} must carry a valid signature by a trusted publisher"))
        } else {
            required.then(|| format!(
                "{detail}; plugins.requireSignature accepts only bundles signed by a trusted publisher"
            ))
        }
    });
    let warning = (refusal.is_none() && matches!(status, "unknown_key" | "expired"))
        .then(|| format!("{detail}: imports as unsigned"));
    Trust {
        view: json!({"status":status,"publisher":publisher,"keyId":key_id,"detail":detail}),
        refusal,
        warning,
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use octipus_plugins::signing::key_id;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    use super::*;

    #[test]
    fn verifies_bundle_domain_and_rejects_tampering() {
        let legacy = parse(r#"{"name":"Example","description":"Example skill"}"#)
            .unwrap_or_else(|refusal| panic!("{}", refusal.1));
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
        let signature =
            key.sign(format!("octipus-skill-bundle-signature/v1\n{}", legacy.hash).as_bytes());
        let mut bundle = json!({
            "format": FORMAT, "version": 1, "skills": legacy.skills, "contentHash": legacy.hash,
            "signature": {
                "alg": "ed25519", "keyId": key_id(&public), "signature": STANDARD.encode(signature.as_ref())
            }
        });
        let result = parse(&bundle.to_string()).unwrap_or_else(|refusal| panic!("{}", refusal.1));
        let sig = result.signature.as_ref().unwrap();
        assert!(verify_skill_bundle(&result.hash, sig, &public));
        assert!(!verify_skill_bundle(
            &format!("sha256:{}", "0".repeat(64)),
            sig,
            &public
        ));
        bundle["skills"][0]["description"] = json!("Changed");
        assert!(
            parse(&bundle.to_string())
                .is_err_and(|e| e.1.contains("changed after it was exported"))
        );
    }

    #[test]
    fn trust_policy_rejects_unsigned_download_and_revoked_paste() {
        assert!(
            trust_view(SignatureCheck::Unsigned, false, false, None)
                .refusal
                .is_none()
        );
        assert!(
            trust_view(SignatureCheck::Unsigned, false, true, None)
                .refusal
                .is_some()
        );
        let revoked = SignatureCheck::Untrusted {
            status: "revoked",
            key_id: "fixture".into(),
            publisher: None,
            detail: "key revoked".into(),
        };
        assert!(trust_view(revoked, false, false, None).refusal.is_some());
    }
}
