//! `credentialVariants` / `redactCredentialData`
//! (src/security/credential-redaction.ts): known credential values and their
//! common encodings masked in a tool's answer. Defense in depth, not taint
//! tracking.

use std::fmt::Write as _;

use base64::Engine as _;
use octipus_models::js::encode_uri_component;
use serde_json::{Map, Value};

const MASK: &str = "[REDACTED_CREDENTIAL]";

/// Each value, its JSON-escaped body, `encodeURIComponent`, base64 and hex;
/// unique, longest (UTF-16 length) first, ties in insertion order.
#[must_use]
pub fn credential_variants(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values.iter().filter(|v| !v.is_empty()) {
        let json = serde_json::to_string(value).unwrap_or_default();
        let escaped = json
            .get(1..json.len().saturating_sub(1))
            .unwrap_or_default()
            .to_owned();
        let hex: String = value.bytes().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
        for v in [
            value.clone(),
            escaped,
            encode_uri_component(value),
            base64::engine::general_purpose::STANDARD.encode(value),
            hex,
        ] {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.encode_utf16().count()));
    out
}

/// `redactCredentialData` over a JSON answer (strings, keys included).
#[must_use]
pub fn redact_credential_data(value: &Value, secrets: &[String]) -> Value {
    fn visit(v: &Value, mask: &dyn Fn(&str) -> String) -> Value {
        match v {
            Value::String(s) => Value::String(mask(s)),
            Value::Array(a) => Value::Array(a.iter().map(|c| visit(c, mask)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, c)| (mask(k), visit(c, mask)))
                    .collect::<Map<_, _>>(),
            ),
            other => other.clone(),
        }
    }
    let variants = credential_variants(secrets);
    let mask = |s: &str| {
        let mut out = s.to_owned();
        for needle in &variants {
            out = out.replace(needle.as_str(), MASK);
        }
        out
    };
    visit(value, &mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_values_and_encodings_longest_first() {
        let secrets = vec!["p\"w d".to_owned(), "user".to_owned(), String::new()];
        let v = credential_variants(&secrets);
        assert_eq!(v[0], "7022772064");
        assert!(v.contains(&"p\\\"w d".to_owned()) && v.contains(&"p%22w%20d".to_owned()));
        let got = redact_credential_data(
            &json!({ "user": ["dXNlcg== p\"w d", 1, null], "n": 2 }),
            &secrets,
        );
        assert_eq!(
            got,
            json!({ "[REDACTED_CREDENTIAL]": ["[REDACTED_CREDENTIAL] [REDACTED_CREDENTIAL]", 1, null], "n": 2 })
        );
    }
}
