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
/// Shortest part of a credential masked on its own because of its name or
/// place (`password` in a JSON credential, the password of a URL): "db" or
/// "on" would mask that word everywhere, and protects little.
pub(crate) const MIN_NAMED_PART: usize = 4;
/// Shortest other part masked on its own: a line of a multi-line credential
/// or any string of a JSON one, which also holds words like "bearer".
pub(crate) const MIN_PART: usize = 12;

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

/// Whether what is called `name` is a secret. `token_type` holds "Bearer".
pub(crate) fn says_secret(name: &str) -> bool {
    let name = name.to_lowercase();
    !name.ends_with("type")
        && ["pass", "pwd", "secret", "token", "key", "credential"]
            .iter()
            .any(|n| name.contains(n))
}

/// `values` and the parts of them that are secrets by themselves, for a text
/// that may show only a part: the strings and numbers of a JSON credential,
/// the lines and `name=value` pairs of a text one, and the password (or the
/// token in place of a user name) inside a URL. Under a name that says secret
/// a part counts from [`MIN_NAMED_PART`] bytes, else from [`MIN_PART`].
#[must_use]
pub fn with_secret_parts(values: impl IntoIterator<Item = String>) -> Vec<String> {
    /// The strings of `v` and whether their name, or that of an object
    /// around them, says secret.
    fn strings(v: Value, named: bool, out: &mut Vec<(String, bool)>) {
        match v {
            Value::String(s) => out.push((s, named)),
            Value::Number(n) if named => out.push((n.to_string(), true)),
            Value::Array(a) => a.into_iter().for_each(|v| strings(v, named, out)),
            Value::Object(o) => {
                for (k, v) in o {
                    let typed = k.to_lowercase().ends_with("type");
                    strings(v, !typed && (named || says_secret(&k)), out);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    let mut all: Vec<String> = values.into_iter().collect();
    for value in &all {
        parts.push((value.clone(), false));
        if let Ok(v @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(value) {
            strings(v, false, &mut parts);
        } else {
            // `host=db password=x`, `.env` lines.
            for pair in value.split(|c: char| c.is_whitespace() || c == ';') {
                if let Some((name, v)) = pair.split_once('=')
                    && says_secret(name)
                    && !name.contains("://")
                {
                    parts.push((v.trim_matches(['"', '\'']).to_owned(), true));
                }
            }
        }
    }
    for (part, named) in parts {
        // The first value is `part` itself.
        let passwords = database_credential_values(&part).into_iter().skip(1);
        all.extend(passwords.filter(|p| p.len() >= MIN_NAMED_PART));
        // `https://<token>@host`.
        if let Ok(url) = url::Url::parse(&part)
            && url.password().is_none()
            && url.username().len() >= MIN_PART
        {
            all.push(url.username().to_owned());
        }
        if part.contains('\n') {
            let lines = part.lines().map(str::trim);
            all.extend(lines.filter(|l| l.len() >= MIN_PART).map(str::to_owned));
        }
        if part.len() >= if named { MIN_NAMED_PART } else { MIN_PART } {
            all.push(part);
        }
    }
    all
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
    mask_credential_data(value, &credential_variants(secrets))
}

/// `value` with every one of `variants` ([`credential_variants`]) masked in its
/// strings, keys included.
#[must_use]
pub fn mask_credential_data(value: &Value, variants: &[String]) -> Value {
    let mask = |s: &str| mask_credentials(s, variants);
    let each = |v: &Value| mask_credential_data(v, variants);
    match value {
        Value::String(s) => Value::String(mask(s)),
        Value::Array(a) => Value::Array(a.iter().map(each).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, c)| (mask(k), each(c)))
                .collect::<Map<_, _>>(),
        ),
        // A login of digits that comes back as a number.
        Value::Number(n) if variants.contains(&n.to_string()) => MASK.into(),
        other => other.clone(),
    }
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
    fn the_parts_of_a_secret_are_masked_too() {
        let mask = |secret: &str, text: &str| {
            let all = with_secret_parts([secret.to_owned()]);
            mask_credentials(text, &credential_variants(&all)).replace(MASK, "#")
        };
        let key = "-----BEGIN KEY-----\nMIIBVgIBADANBgkq\nshort\n";
        assert_eq!(mask(key, "  MIIBVgIBADANBgkq\n  short"), "  #\n  short");
        assert_eq!(mask(key, key), "#");
        assert_eq!(mask("p\"w", "a p\"w b p\\\"w"), "a # b #");

        // Short only under a name that says secret, and not too short.
        let login = r#"{"user": "xavier", "password": "hunter22", "PIN_KEY": "on"}"#;
        assert_eq!(mask(login, "xavier hunter22 on"), "xavier # on");
        let nested =
            r#"{"tokens": [{"token_type": "bearer", "v": "ab12"}], "t": ["refresh-token-1"]}"#;
        assert_eq!(mask(nested, "bearer ab12 refresh-token-1"), "bearer # #");

        let dsn = "postgres://app:dsnPassw0rd9@db.internal:5432/app";
        assert_eq!(mask(dsn, "PGPASSWORD=dsnPassw0rd9 app"), "PGPASSWORD=# app");
        assert_eq!(mask(dsn, dsn), "#");
        let inside = format!(r#"{{"url": "{dsn}"}}"#);
        assert_eq!(mask(&inside, "dsnPassw0rd9"), "#");
        assert_eq!(mask("https://u:p%40ssw@h/", "p@ssw p%40ssw u"), "# # u");
        assert_eq!(mask("https://u:pw@h/", "pw"), "pw");
        let as_user = "https://ghp_0123456789@github.com/o/r";
        assert_eq!(mask(as_user, "t ghp_0123456789"), "t #");

        let pin = r#"{"password": 73519846, "port": 5432}"#;
        assert_eq!(mask(pin, "73519846 on 5432"), "# on 5432");
        let conninfo = "host=db1.internal password=hunter22";
        assert_eq!(mask(conninfo, "db1 hunter22"), "db1 #");
        let env = "URL=https://h/\nAPI_TOKEN=\"ab12cd\"\n";
        assert_eq!(mask(env, "ab12cd https"), "# https");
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
