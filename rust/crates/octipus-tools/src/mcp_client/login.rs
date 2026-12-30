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

/// How much of a text [`without_secrets`] keeps.
const MAX_TEXT_BYTES: usize = 4 * 1024;

/// `text` without what looks like a login in it, for one the config does not
/// know: a token, the password of an address, `Bearer x` and the value of a
/// name that says login, as programs, JSON and Python write it. Of a long text
/// only the end, from the start of a line if there is one.
#[must_use]
pub fn without_secrets(text: &str) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return without_secrets_of(text, text);
    }
    // The name of a login may stand right before the part that is kept.
    let seen = end_of(text, 2 * MAX_TEXT_BYTES);
    let masked = without_secrets_of(seen, seen);
    let whole = if seen.len() < text.len() {
        // What it begins with may be half a login.
        let after = masked
            .split_once('\n')
            .or_else(|| masked.split_once(char::is_whitespace));
        after.map_or("", |(_, rest)| rest)
    } else {
        &masked
    };
    format!("[cut] {}", end_of(whole, MAX_TEXT_BYTES))
}

/// The last `max` bytes of `text`, in whole characters.
fn end_of(text: &str, max: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(max))..]
}

/// `part` of `text` without what looks like a login in `text`.
pub(super) fn without_secrets_of(text: &str, part: &str) -> String {
    let mut found = Found::default();
    let words: Vec<&str> = text.split(ends_word).filter(|w| !w.is_empty()).collect();
    for (i, word) in words.iter().enumerate() {
        if let Some(at) = word.find("://") {
            // `DSN=postgres://…`
            let scheme = |c: char| c.is_ascii_alphanumeric() || "+.-".contains(c);
            found.address(&word[word[..at].trim_end_matches(scheme).len()..]);
        }
        for part in word.split([':', '=', '/', '@', '&', '?']) {
            if random(part, 16) {
                found.add(part, false);
            }
        }
        if is_scheme(word)
            && let Some(next) = words.get(i + 1).filter(|next| !says_variable(next))
        {
            found.add(next, true);
        }
    }
    let assigned = assigned(text);
    // `{"name": "password", "value": "x"}`
    let listed = assigned.windows(2).filter_map(|pair| match pair {
        [(name, said), (value, login)]
            if name.eq_ignore_ascii_case("name") && value.eq_ignore_ascii_case("value") =>
        {
            Some((*said, *login))
        }
        _ => None,
    });
    let named = assigned.iter().copied().chain(listed);
    for (name, value) in named.chain(options(text)) {
        if says_login(name) && !says_error(name) && !says_variable(value) && !says_place(value) {
            // A phrase is one value; `Bearer x` and cookies are looked into.
            let first = value.split(' ').next().unwrap_or_default();
            if first == value || is_scheme(first) || name.to_lowercase().contains("cookie") {
                found.named(name, value);
            } else {
                found.add(value, true);
            }
        }
    }
    mask_credentials(part, &credential_variants(&found.0))
}

fn is_scheme(word: &str) -> bool {
    word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic")
}

fn ends_word(c: char) -> bool {
    c.is_whitespace() || "\"'`,;<>()[]{}".contains(c)
}

fn is_quote(c: char) -> bool {
    "\"'`".contains(c)
}

fn in_name(c: char) -> bool {
    c.is_alphanumeric() || "_-.".contains(c)
}

/// Each `name=value` and `name: value` in `text`, with spaces and quotes around
/// both or without.
fn assigned(text: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    // The line `at` is in: its end, its last `=`, and whether a cookie took it
    // to its end. Then what follows a second one is in there already.
    let (mut end, mut last, mut taken) = (0, 0, false);
    for (at, sign) in text.match_indices(['=', ':']) {
        if at >= end {
            end = text[at..].find('\n').map_or(text.len(), |n| at + n);
            last = text[at..end].rfind('=').map_or(0, |n| at + n);
            taken = false;
        }
        let after = &text[at + 1..];
        // `https://`, `module::name`
        if sign == ":" && (after.starts_with("//") || after.starts_with(':')) {
            continue;
        }
        // `os.environ['name'] = value`
        let before =
            text[..at].trim_end_matches(|c: char| is_quote(c) || c == ' ' || c == '\\' || c == ']');
        let name = &before[before.trim_end_matches(in_name).len()..];
        if name.is_empty() {
            continue;
        }
        let after = after.trim_start_matches(['=', ':', '>']);
        let from = text.len() - after.len();
        let line = text[from..end].trim();
        if name.to_lowercase().contains("cookie") && !line.starts_with(is_quote) && last >= from {
            if !taken {
                found.push((name, line));
                taken = !says_error(name);
            }
        } else if let Some(value) = value(after) {
            found.push((name, value));
        }
    }
    found
}

/// Each `--name value` in `text`, also as a list: `'--name', 'value'`.
fn options(text: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices('-') {
        if text[..at].ends_with(|c: char| in_name(c) || c == '/') {
            continue;
        }
        let rest = &text[at..];
        let (name, after) = rest.split_at(rest.len() - rest.trim_start_matches(in_name).len());
        let listed = after
            .trim_start_matches('\\')
            .strip_prefix(is_quote)
            .and_then(|r| r.trim_start().strip_prefix(','));
        let after = listed.unwrap_or(after);
        if (listed.is_some() || after.starts_with(char::is_whitespace))
            && let Some(value) = value(after)
            && !value.starts_with('-')
        {
            found.push((name, value));
        }
    }
    found
}

/// The value `text` starts with: up to the end of its quotes, else one word.
fn value(text: &str) -> Option<&str> {
    let opens = |c: char| c.is_whitespace() || "\\[(".contains(c);
    let rest = text.trim_start_matches(opens);
    let escaped = text[..text.len() - rest.len()].ends_with('\\');
    // Python's `b'…'`
    let rest = rest
        .strip_prefix(['b', 'u', 'r'])
        .filter(|r| r.starts_with(is_quote))
        .unwrap_or(rest);
    let quoted = rest.strip_prefix(is_quote);
    if let (Some(inside), Some(quote)) = (quoted, rest.chars().next()) {
        let end = inside
            .match_indices(quote)
            .map(|(at, _)| at)
            .find(|at| escaped || !inside[..*at].ends_with('\\'));
        if let Some(end) = end
            && !inside[..end].contains('\n')
        {
            let value = &inside[..end];
            return Some(if escaped {
                value.trim_end_matches('\\')
            } else {
                value
            });
        }
    }
    let rest = quoted.unwrap_or(rest);
    let word = rest.split(ends_word).next().unwrap_or_default();
    // A name of its own, as in the lines below `auth:`.
    (!word.is_empty() && !word.ends_with(':')).then(|| word.trim_end_matches('.'))
}

/// The name of an error is no name of a login: `KeyError: …`.
fn says_error(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with("error") || lower.ends_with("exception")
}

/// Only the name of a variable, such as `OPENAI_API_KEY`: what is missing.
fn says_variable(value: &str) -> bool {
    value.contains('_') && value.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
}

/// Line and column after the name of a file: `auth.js:12:5`.
fn says_place(value: &str) -> bool {
    value.contains(':') && value.bytes().all(|b| b.is_ascii_digit() || b == b':')
}

#[derive(Default)]
struct Found(Vec<String>);

impl Found {
    /// `value`, if masking it leaves other text readable: "1" or "true" would
    /// go everywhere, and protects nothing.
    fn add(&mut self, value: &str, named: bool) {
        let least = if named { MIN_NAMED_PART } else { MIN_PART };
        let switch = ["true", "false", "null", "none", "undefined"]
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
            (
                "DSN=postgres://app:pa55word@db/crm",
                "DSN=postgres://#@db/crm",
            ),
            // JSON and Python
            (r#"{"password": "hunter2pass"}"#, r##"{"password": "#"}"##),
            (
                r#"{"password":"hunter2pass","user":"ann"}"#,
                r##"{"password":"#","user":"ann"}"##,
            ),
            (
                r#""{\"password\": \"hunter2pass\"}""#,
                r##""{\"password\": \"#\"}""##,
            ),
            (
                r#"{"pass": "correct horse, 1 \" staple"}"#,
                r##"{"pass": "#"}"##,
            ),
            (
                r#"{"pin": 4711, "retries": 3}"#,
                r#"{"pin": #, "retries": 3}"#,
            ),
            (r#"{"tokens": ["abcd-efgh"]}"#, r##"{"tokens": ["#"]}"##),
            ("{'token': 'abcd-efgh'}", "{'token': '#'}"),
            ("{'token': b'abcd-efgh'}", "{'token': b'#'}"),
            (
                "os.environ['API_KEY'] = 'abcd-efgh'",
                "os.environ['API_KEY'] = '#'",
            ),
            (
                r#"{"Authorization": "Bearer abcd1234"} abcd1234"#,
                r##"{"Authorization": "#"} #"##,
            ),
            (
                r#"[{"name": "password", "value": "hunter2pass"}, {"name": "plant", "value": "rose"}]"#,
                r##"[{"name": "password", "value": "#"}, {"name": "plant", "value": "rose"}]"##,
            ),
            (r#"{"Cookie": "sid=c00kie; a=1"}"#, r##"{"Cookie": "#"}"##),
            // Settings files and command lines
            ("password = hunter2pass", "password = #"),
            ("password: hunter2pass.", "password: #."),
            ("password => hunter2pass", "password => #"),
            (
                "auth:\n  user: ann\n  password: hunter2pass",
                "auth:\n  user: ann\n  password: #",
            ),
            ("Cookie: sid=c00kie; a=1\nHost: x", "Cookie: #\nHost: x"),
            (
                "Cookie: a=1; cookie=c00kie\nCookie: b=rose1",
                "Cookie: #\nCookie: #",
            ),
            ("CookieError: Cookie: sid=c00kie", "CookieError: Cookie: #"),
            (
                "run --password hunter2pass --port 80",
                "run --password # --port 80",
            ),
            ("run --password 'hunter2 pass' -v", "run --password '#' -v"),
            (
                "['run', '--password', 'hunter2pass', '-v']",
                "['run', '--password', '#', '-v']",
            ),
        ] {
            let masked = without_secrets(said).replace("[REDACTED_CREDENTIAL]", "#");
            assert_eq!(masked, left);
            assert_eq!(
                without_secrets(&without_secrets(said)),
                without_secrets(said)
            );
        }
    }

    #[test]
    fn a_long_text_takes_little_time_and_memory() {
        let start = std::time::Instant::now();
        let line = "cookie=a ".repeat(1024 * 1024 / 9);
        let found: usize = assigned(&line).iter().map(|(_, value)| value.len()).sum();
        assert!(found <= line.len(), "{found}");
        assert!(without_secrets(&line).len() <= MAX_TEXT_BYTES + 6);
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }

    #[test]
    fn of_a_long_text_the_end_is_kept() {
        // The cut goes through a character, and later through the login.
        for more in 0..20 {
            let login = format!("password=hunter2pass {}", "é".repeat(2042 + more));
            let said = without_secrets(&format!("{}{login}", "x\n".repeat(9000)));
            assert!(said.starts_with("[cut] ") && said.ends_with('é'), "{said}");
            assert!(!said.contains("pass "), "{said}");
        }
        // The part that is looked at begins somewhere in the first lines, and
        // the token after them is masked: all of that part is shown.
        let first = "Cookie: theme=x; sid=c00kie99; b=2\nAuthorization: Bearer abcd1234\n";
        for more in 0..first.len() {
            let token = "7".repeat(2 * MAX_TEXT_BYTES - more - "token=a end".len());
            let text = format!("{}{first}token=a{token} end", "x\n".repeat(99));
            let said = without_secrets(&text);
            assert!(said.ends_with(" end"), "{said}");
            for part in ["c00", "ie99", "abcd", "234"] {
                assert!(!said.contains(part), "{more}: {said}");
            }
        }
        // What is masked can leave little of the part that is looked at.
        let long = format!("{}token={} end", "a1".repeat(9000), "b2".repeat(4000));
        assert_eq!(without_secrets(&long), "[cut] end");
        assert_eq!(without_secrets("é end"), "é end");
    }

    #[test]
    fn what_a_server_misses_stays_readable() {
        for said in [
            "KeyError: 'OPENAI_API_KEY'",
            "KeyError: 'openai_api_key'",
            "Missing key: OPENAI_API_KEY",
            r#"{"missing_key": "OPENAI_API_KEY"}"#,
            "TokenError: Expected a string. Expected a number.",
            "InvalidTokenException: Expected a string",
            r#"{"password": "", "user": "ann"}"#,
            r#"{"auth": {"user": "ann"}, "tokens": [], "retries": 3}"#,
            "usage: server --api-key <key> --token --verbose",
            "    at login (/app/auth.js:12:5)",
            "octipus_auth::check failed, tokens >= 4096",
            "token === undefined",
        ] {
            assert_eq!(without_secrets(said), said);
        }
        let plain = "Error: Cannot find module 'left-pad'\n    at main.js:12:5 (port 3005)";
        assert_eq!(without_secrets(plain), plain);
    }
}
