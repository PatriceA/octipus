//! What of a server's config is a login, so that a server that repeats it does
//! not hand it on.

use base64::Engine as _;
use serde_json::Value;

use super::config::Server;
use crate::credential_redaction::{
    MIN_NAMED_PART, MIN_PART, credential_variants, mask_credentials, says_secret, with_secret_parts,
};

/// The logins in `server` as [`crate::credential_redaction::mask_credentials`]
/// takes them: the values of its environment and headers, and what looks like a
/// login in its addresses and arguments.
pub(super) fn variants(server: &Server) -> Vec<String> {
    let mut found = Found::default();
    for map in ["env", "headers"] {
        for (name, value) in server
            .get(map)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(value) = value.as_str() {
                found.setting(name, value);
            }
        }
    }
    for key in ["sseUrl", "postUrl"] {
        if let Some(address) = server.get(key).and_then(Value::as_str) {
            found.add(address, false);
            found.address(address);
        }
    }
    let args: Vec<&str> = server
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for (i, arg) in args.iter().enumerate() {
        found.argument(arg, args.get(i + 1).copied());
    }
    credential_variants(&found.0)
}

/// `text` without what looks like a login in it, for one the config does not
/// know: a token, the password of an address, the value of `password=x`,
/// `token: x` or `Bearer x`.
#[must_use]
pub fn without_secrets(text: &str) -> String {
    let mut found = Found::default();
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "\"'`,;<>()[]{}".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, word) in words.iter().enumerate() {
        found.parts(word);
        found.address(word);
        for part in word.split([':', '=', '/', '@', '&', '?']) {
            if random(part, 16) {
                found.add(part, false);
            }
        }
        let next = words.get(i + 1).copied().unwrap_or_default();
        let (name, value) = word.split_once(['=', ':']).unwrap_or(("", ""));
        if word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic") {
            found.add(next, true);
        } else if says_login(name) && !value.starts_with("//") {
            found.add(if value.is_empty() { next } else { value }, true);
        }
    }
    mask_credentials(text, &credential_variants(&found.0))
}

#[derive(Default)]
struct Found(Vec<String>);

impl Found {
    /// `value`, if masking it leaves other text readable: "1" or "true" would
    /// go everywhere, and protects nothing.
    fn add(&mut self, value: &str, named: bool) {
        let least = if named { MIN_NAMED_PART } else { MIN_PART };
        let switch = ["true", "false", "null", "none"]
            .iter()
            .any(|w| value.eq_ignore_ascii_case(w));
        if value.len() >= least && !switch {
            self.0.push(value.to_owned());
        }
    }

    /// An environment variable or a header. One whose name says nothing is a
    /// login unless it is a folder or reads like words.
    fn setting(&mut self, name: &str, value: &str) {
        let value = value.trim();
        if !says_login(name) && !value.starts_with('/') && !words(value) {
            self.add(value, false);
        }
        self.named(name, value);
    }

    /// The secrets inside `value`, not `value` itself.
    fn parts(&mut self, value: &str) {
        for part in with_secret_parts([value.to_owned()]) {
            if part != value {
                self.add(&part, true);
            }
        }
    }

    /// The value of an environment variable, a header or an option.
    fn named(&mut self, name: &str, value: &str) {
        let value = value.trim();
        let lower = name.to_lowercase();
        let secret = says_login(name);
        if secret {
            self.add(value, true);
        }
        self.parts(value);
        self.address(value);
        if lower.contains("cookie") {
            for (_, v) in value.split(';').filter_map(|c| c.split_once('=')) {
                let v = v.trim();
                // `theme=dark`
                if v.len() >= 6 || !v.chars().all(char::is_alphabetic) {
                    self.add(v, true);
                }
            }
        }
        // `Bearer <token>`, `Basic <base64 of user:password>`.
        if secret && let Some((_, token)) = value.split_once(' ') {
            let token = token.trim();
            self.add(token, true);
            if let Ok(plain) = base64::engine::general_purpose::STANDARD.decode(token)
                && let Ok(plain) = String::from_utf8(plain)
                && let Some((_, password)) = plain.split_once(':')
            {
                self.add(password, true);
                self.add(&plain, true);
            }
        }
    }

    /// The user and password of an address, its query, and parts of its path
    /// that are no words.
    fn address(&mut self, address: &str) {
        let Ok(url) = url::Url::parse(address) else {
            return;
        };
        if !url.has_host() {
            return;
        }
        self.parts(address);
        if let Some(password) = url.password() {
            // As HTTP sends them.
            self.add(&format!("{}:{password}", url.username()), true);
        }
        for (name, value) in url.query_pairs() {
            self.add(&value, says_login(&name));
        }
        for part in url.path().split('/').filter(|p| random(p, 16)) {
            self.add(part, false);
        }
    }

    fn argument(&mut self, arg: &str, next: Option<&str>) {
        self.parts(arg);
        self.address(arg);
        if random(arg, 20) {
            self.add(arg, false);
        }
        // `--api-key=x`, `API_KEY=x`, `Authorization: Bearer x`.
        if let Some((name, value)) = arg.split_once('=').or_else(|| arg.split_once(": "))
            && !name.contains(['/', ' '])
            && says_login(name)
        {
            self.named(name, value);
        } else if (arg == "-p" || arg.starts_with('-') && says_login(arg))
            && let Some(value) = next.filter(|n| !n.starts_with('-'))
        {
            self.add(value, true);
            self.named(arg, value);
        }
    }
}

/// [`says_secret`], the names of headers, and `pw` and `pin` as words of their
/// own.
fn says_login(name: &str) -> bool {
    let lower = name.to_lowercase();
    says_secret(name)
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w, "pw" | "pin"))
        || ["auth", "cookie", "login", "session"]
            .iter()
            .any(|n| lower.contains(n))
}

/// Whether `text` is only words and short numbers, such as `application/json`
/// or `garden-tracker`. A password made of words looks the same.
fn words(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
        .all(|part| {
            let lower = |s: &str| s.chars().all(|c| c.is_alphabetic() && !c.is_uppercase());
            let capital = part.chars().next().map_or(0, char::len_utf8);
            let number = part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit());
            let word = part.chars().count() <= 12
                && (lower(&part[capital..]) || part.chars().all(char::is_uppercase))
                && part.chars().all(char::is_alphabetic);
            number || word
        })
}

/// Whether `text` reads like a token: long, with letters and digits.
fn random(text: &str, least: usize) -> bool {
    text.len() >= least
        && text.bytes().any(|b| b.is_ascii_digit())
        && text.bytes().any(|b| b.is_ascii_alphabetic())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~%+".contains(&b))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::credential_redaction::mask_credential_data;

    fn masked(server: &Value, text: &str) -> String {
        let variants = variants(server.as_object().unwrap());
        mask_credentials(text, &variants).replace("[REDACTED_CREDENTIAL]", "#")
    }

    #[test]
    fn a_login_is_found_wherever_it_is_configured() {
        let remote = json!({
            "sseUrl": "https://ann:pa55word@tracker.example/hook/T00B11C22D33E44F55/mcp?api_key=k3y9&view=board",
            "headers": {"Authorization": "Bearer abc123def", "X-Login": "s3cret", "Cookie": "sid=c00kie; a=1"},
        });
        for secret in [
            "pa55word",
            "T00B11C22D33E44F55",
            "k3y9",
            "abc123def",
            "Bearer abc123def",
            "s3cret",
            "c00kie",
            "YW5uOnBhNTV3b3Jk", // ann:pa55word, as HTTP sends it
        ] {
            assert_eq!(
                masked(&remote, &format!("a {secret} b")),
                "a # b",
                "{secret}"
            );
        }
        assert_eq!(
            masked(&remote, "ann at tracker.example, board 1"),
            "ann at tracker.example, board 1"
        );
        let basic = json!({"headers": {"authorization": "Basic YW5uOnBhNTV3b3Jk"}});
        assert_eq!(masked(&basic, "ann pa55word"), "ann #");
        let program = json!({
            "env": {"API_TOKEN": "t0ken", "DSN": "postgres://u:dbPassw0rd@db/x", "DB_PW": "rose",
                "PIN": "4711", "SEED": "correct1horse2", "OTHER": "XkPqRtYuWzAb"},
            "args": ["-p", "tulip", "-y", "@scope/server-9-with-a-long-name", "--api-key", "opt1on", "--password=0ther",
                "--header", "X-Key: he4der", "ghp_0123456789abcdefghij", "https://u:arg5ecret@h/"],
        });
        for secret in [
            "t0ken",
            "dbPassw0rd",
            "opt1on",
            "0ther",
            "he4der",
            "ghp_0123456789abcdefghij",
            "arg5ecret",
            "rose",
            "4711",
            "tulip",
            "correct1horse2",
            "XkPqRtYuWzAb",
        ] {
            assert_eq!(
                masked(&program, &format!("a {secret} b")),
                "a # b",
                "{secret}"
            );
        }
    }

    #[test]
    fn a_login_of_digits_is_masked_as_a_number_too() {
        let server = json!({"env": {"PIN": "4711"}});
        let variants = variants(server.as_object().unwrap());
        let answer = json!({"pin": 4711, "all": [47110, 4711], "text": "is 4711", "ok": true});
        let mask = "[REDACTED_CREDENTIAL]";
        assert_eq!(
            mask_credential_data(&answer, &variants),
            json!({"pin": mask, "all": [47110, mask], "text": format!("is {mask}"), "ok": true})
        );
    }

    #[test]
    fn ordinary_values_stay_readable() {
        let server = json!({
            "env": {"DEBUG": "1", "TOKEN_CHECK": "true", "PIN_KEY": "123", "REGION": "eu-west",
                "TEAM": "garden-tracker", "SHIPPING": "spinning top", "LOCALE": "en_GB.UTF-8",
                "ROOT": "/srv/projects/plants"},
            "args": ["-c", "run", "--root=/srv/projects/plants", "--view=all-the-plants", "--key-file", "-v", "practice-server"],
            "headers": {"Accept-Language": "de", "Accept": "application/json", "Content-Type": "application/json; charset=utf-8"},
        });
        let text = "1 true 123 eu-west run practice-server de application/json garden-tracker \
                    spinning top en_GB.UTF-8 application/json; charset=utf-8 \
                    /srv/projects/plants all-the-plants";
        assert_eq!(masked(&server, text), text);
    }

    #[test]
    fn a_login_nobody_configured_is_found_in_a_text() {
        for (said, left) in [
            ("invalid API key sk-abc123def456ghi789", "invalid API key #"),
            ("Incorrect key: hunter2pass", "Incorrect key: #"),
            ("password=hunter2 rejected", "password=# rejected"),
            ("Authorization: Bearer abcd1234", "Authorization: # #"),
            (
                "cannot reach postgres://app:pa55word@db:5432/crm",
                "cannot reach postgres://#@db:5432/crm",
            ),
            ("GET /v1/x?token=abc987 401", "GET /v1/x?token=# 401"),
        ] {
            let masked = without_secrets(said).replace("[REDACTED_CREDENTIAL]", "#");
            assert_eq!(masked, left);
        }
        let plain = "Error: Cannot find module 'left-pad'\n    at main.js:12:5 (port 3005)";
        assert_eq!(without_secrets(plain), plain);
    }
}
