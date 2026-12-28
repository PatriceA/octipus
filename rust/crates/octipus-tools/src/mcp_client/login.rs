//! What of a server's config is a login, so that a server that repeats it does
//! not hand it on.

use base64::Engine as _;
use serde_json::Value;

use super::config::Server;
use crate::credential_redaction::{
    MIN_NAMED_PART, MIN_PART, credential_variants, says_secret, with_secret_parts,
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
                found.named(name, value);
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

#[derive(Default)]
struct Found(Vec<String>);

impl Found {
    /// `value`, if masking it leaves other text readable: "1" or "true" would
    /// go everywhere, and protects nothing. A folder is no login.
    fn add(&mut self, value: &str, named: bool) {
        let least = if named { MIN_NAMED_PART } else { MIN_PART };
        let word = value.len() < 6 && value.chars().all(char::is_alphabetic);
        let folder = !named && value.starts_with('/');
        if value.len() >= least && !word && !folder {
            self.0.push(value.to_owned());
        }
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
        self.add(value, secret);
        self.parts(value);
        self.address(value);
        if lower.contains("cookie") {
            for (_, v) in value.split(';').filter_map(|c| c.split_once('=')) {
                self.add(v.trim(), true);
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
            self.add(&value, says_secret(&name));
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
        } else if arg.starts_with('-')
            && says_login(arg)
            && let Some(value) = next.filter(|n| !n.starts_with('-'))
        {
            self.named(arg, value);
        }
    }
}

/// [`says_secret`], and the names of headers.
fn says_login(name: &str) -> bool {
    let lower = name.to_lowercase();
    says_secret(name)
        || ["auth", "cookie", "login", "session"]
            .iter()
            .any(|n| lower.contains(n))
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
    use crate::credential_redaction::mask_credentials;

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
            "env": {"API_TOKEN": "t0ken", "DSN": "postgres://u:dbPassw0rd@db/x"},
            "args": ["-y", "@scope/server-9-with-a-long-name", "--api-key", "opt1on", "--password=0ther",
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
        ] {
            assert_eq!(
                masked(&program, &format!("a {secret} b")),
                "a # b",
                "{secret}"
            );
        }
    }

    #[test]
    fn ordinary_values_stay_readable() {
        let server = json!({
            "env": {"DEBUG": "1", "TOKEN_CHECK": "true", "KEY_MODE": "json", "PIN_KEY": "123", "REGION": "eu-west",
                "ROOT": "/srv/projects/plants"},
            "args": ["-c", "run", "--root=/srv/projects/plants", "--view=all-the-plants", "--key-file", "-v", "practice-server"],
            "headers": {"Accept-Language": "de"},
        });
        let text = "1 true json 123 eu-west run practice-server de \
                    /srv/projects/plants all-the-plants";
        assert_eq!(masked(&server, text), text);
    }
}
