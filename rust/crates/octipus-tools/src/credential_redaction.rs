//! `credentialVariants` / `redactCredentialData`
//! (src/security/credential-redaction.ts): known credential values and their
//! common encodings masked in a tool's answer. Defense in depth, not taint
//! tracking.

use std::fmt::Write as _;

use base64::Engine as _;
use octipus_models::js::encode_uri_component;
use serde_json::{Map, Value};

const MASK: &str = "[REDACTED_CREDENTIAL]";
/// Shortest base64/hex form masked (see [`credential_variants`]).
const MIN_ENCODED: usize = 8;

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
        let b64 = base64::engine::general_purpose::STANDARD.encode(value);
        // Deviation from Node: a base64/hex form under MIN_ENCODED chars
        // (a secret of three bytes or fewer) is not masked. "pw" as hex is
        // "7077", which would also mask "port 7077" in an unrelated
        // diagnostic; the value itself is still masked wherever it appears.
        let encoded = [b64, hex].into_iter().filter(|e| e.len() >= MIN_ENCODED);
        for v in [value.clone(), escaped, encode_uri_component(value)]
            .into_iter()
            .chain(encoded)
        {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.encode_utf16().count()));
    out
}

/// `databaseCredentialValues(dsn)`: the DSN, its URL password (as written
/// and `decodeURIComponent`-decoded) and password-like query parameters;
/// an unparsable DSN is masked whole.
#[must_use]
pub fn database_credential_values(dsn: &str) -> Vec<String> {
    let mut values = vec![dsn.to_owned()];
    if let Ok(url) = url::Url::parse(dsn) {
        if let Some(p) = url.password().filter(|p| !p.is_empty()) {
            values.push(p.to_owned());
            if let Some(decoded) = decode_uri_component(p) {
                values.push(decoded);
            }
        }
        for (name, value) in url.query_pairs() {
            let password_like = [
                "password",
                "passwd",
                "pwd",
                "pass",
                "sslpassword",
                "ssl_password",
                "sslkey_password",
            ]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n));
            if !value.is_empty() && password_like {
                values.push(value.into_owned());
            }
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for v in values {
        if !unique.contains(&v) {
            unique.push(v);
        }
    }
    unique
}

/// `decodeURIComponent`; `None` where it throws (bad escape, bad UTF-8).
#[must_use]
pub fn decode_uri_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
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
    visit(value, &|s| mask_credentials(s, &variants))
}

/// `text` with every one of `variants` ([`credential_variants`]) masked.
#[must_use]
pub fn mask_credentials(text: &str, variants: &[String]) -> String {
    let mut out = text.to_owned();
    for needle in variants {
        if out.contains(needle.as_str()) {
            out = out.replace(needle.as_str(), MASK);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn database_values_match_node() {
        assert_eq!(
            database_credential_values("postgres://u:p%40ss@h/db?sslpassword=k&Pwd=&app=x"),
            [
                "postgres://u:p%40ss@h/db?sslpassword=k&Pwd=&app=x",
                "p%40ss",
                "p@ss",
                "k"
            ]
        );
        assert_eq!(
            database_credential_values("postgres://u:bad%zz@h/db"),
            ["postgres://u:bad%zz@h/db", "bad%zz"]
        );
        assert_eq!(database_credential_values("not a url"), ["not a url"]);
    }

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

    /// KI #70: a short credential is masked as written (and in JSON/URI
    /// form) while digits or words that only equal its short hex or base64
    /// form survive in unrelated diagnostics; longer values keep every
    /// encoding.
    #[test]
    fn short_credentials_are_masked_without_corrupting_unrelated_diagnostics() {
        let secrets = vec!["pw".to_owned(), "hunter22".to_owned()];
        let v = credential_variants(&secrets);
        assert!(!v.contains(&"7077".to_owned()) && !v.contains(&"cHc=".to_owned()));
        assert!(
            v.contains(&"68756e7465723232".to_owned()) && v.contains(&"aHVudGVyMjI=".to_owned())
        );
        let got = redact_credential_data(
            &json!({
                "error": "auth failed for pw on port 7077 (cHc= seen)",
                "leak": "aHVudGVyMjI= 68756e7465723232 hunter22",
            }),
            &secrets,
        );
        assert_eq!(
            got,
            json!({
                "error": "auth failed for [REDACTED_CREDENTIAL] on port 7077 (cHc= seen)",
                "leak": "[REDACTED_CREDENTIAL] [REDACTED_CREDENTIAL] [REDACTED_CREDENTIAL]",
            })
        );
    }
}
