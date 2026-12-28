//! src/channels/email/headers.ts: the header checks of the email channel,
//! pure. The raw header block in order, mail that must never be answered
//! (auto replies, lists, bounces, our own), and whether the receiving server
//! authenticated the sender: only the TOPMOST `Authentication-Results`
//! header under a trusted authserv-id counts, parsed by the RFC 8601 grammar,
//! and it must report `dmarc=pass` with `header.from` equal to the From
//! domain. Anything that does not parse fails the check.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use octipus_models::js;
use regex::Regex;

fn rx(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("{e}"))
}

/// One unfolded header; `name` lower-cased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderLine {
    pub(crate) name: String,
    pub(crate) value: String,
}

/// A header block with a bare CR (it hides a header from some readers).
#[derive(Debug)]
pub(crate) struct MalformedHeaders;

/// latin1: one byte, one character (as `Buffer.toString('latin1')`).
fn latin1(raw: &[u8]) -> String {
    raw.iter().map(|&b| char::from(b)).collect()
}

/// Byte offset of the first `\r?\n\r?\n`, the end of the header block.
fn block_end(raw: &[u8]) -> Option<usize> {
    let n = raw.len();
    (0..n).find(|&i| {
        let mut j = i;
        if raw[j] == b'\r' {
            j += 1;
        }
        if j >= n || raw[j] != b'\n' {
            return false;
        }
        j += 1;
        if j < n && raw[j] == b'\r' {
            j += 1;
        }
        j < n && raw[j] == b'\n'
    })
}

/// `headerBlock`: the raw header block.
pub(crate) fn header_block(raw: &[u8]) -> &[u8] {
    block_end(raw).map_or(raw, |end| &raw[..end])
}

/// `headerLines`: the header block, unfolded, topmost first.
pub(crate) fn header_lines(raw: &[u8]) -> Result<Vec<HeaderLine>, MalformedHeaders> {
    let block = latin1(header_block(raw));
    let bytes = block.as_bytes();
    if bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
    {
        return Err(MalformedHeaders);
    }
    let mut lines: Vec<HeaderLine> = Vec::new();
    for line in block.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        if line.starts_with([' ', '\t'])
            && let Some(last) = lines.last_mut()
        {
            last.value.push(' ');
            last.value.push_str(js::trim(line));
            continue;
        }
        let Some(colon) = line.find(':').filter(|&c| c > 0) else {
            continue;
        };
        lines.push(HeaderLine {
            name: js::trim(&line[..colon]).to_lowercase(),
            value: js::trim(&line[colon + 1..]).to_owned(),
        });
    }
    Ok(lines)
}

fn all<'a>(lines: &'a [HeaderLine], name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    lines
        .iter()
        .filter(move |l| l.name == name)
        .map(|l| l.value.as_str())
}

/// `asciiDomain`: punycode, lower-cased; `""` when not a domain name.
pub(crate) fn ascii_domain(domain: &str) -> String {
    let d = js::trim(domain);
    let d = d.strip_suffix('.').unwrap_or(d);
    if d.is_empty() || d.chars().any(|c| c.is_whitespace() || "[]@".contains(c)) {
        return String::new();
    }
    match url::Host::parse(d) {
        Ok(url::Host::Domain(s)) => s.to_lowercase(),
        Ok(url::Host::Ipv4(ip)) => ip.to_string(),
        _ => String::new(),
    }
}

/// `domainOf`: the domain of an address in ASCII form; `""` without one.
pub(crate) fn domain_of(address: &str) -> String {
    address
        .rfind('@')
        .map_or_else(String::new, |at| ascii_domain(&address[at + 1..]))
}

/// `messageIds`: the `<id>` tokens of a Message-ID / In-Reply-To / References value.
pub(crate) fn message_ids(value: Option<&str>) -> Vec<String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| rx(r"<[^<>\s]{1,995}>"));
    ID.find_iter(value.unwrap_or_default())
        .map(|m| m.as_str().to_owned())
        .collect()
}

/// `header(lines, name)`: the first value.
pub(crate) fn first<'a>(lines: &'a [HeaderLine], name: &'a str) -> Option<&'a str> {
    all(lines, name).next()
}

/// `loopReason`: why this mail must never be answered, or `None`.
pub(crate) fn loop_reason(lines: &[HeaderLine], from: &str, own: &str) -> Option<&'static str> {
    static REPORT: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^multipart/report\b"));
    static BULK: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^(bulk|list|junk|auto_reply)\b"));
    static EMPTY_PATH: LazyLock<Regex> = LazyLock::new(|| rx(r"^<\s*>$"));
    if message_ids(first(lines, "message-id")).len() != 1 {
        return Some("no_message_id");
    }
    if from.to_lowercase() == own.to_lowercase() {
        return Some("own_address");
    }
    // `from.slice(0, from.lastIndexOf('@'))`: without an `@`, all but the last character.
    let local = match from.rfind('@') {
        Some(at) => &from[..at],
        None => from.char_indices().last().map_or("", |(i, _)| &from[..i]),
    }
    .to_lowercase();
    if local == "mailer-daemon" || local == "postmaster" {
        return Some("bounce");
    }
    if all(lines, "return-path").any(|v| EMPTY_PATH.is_match(js::trim(v))) {
        return Some("bounce");
    }
    if all(lines, "content-type").any(|v| REPORT.is_match(js::trim(v))) {
        return Some("bounce");
    }
    let auto = |v: &str| {
        js::trim(v)
            .to_lowercase()
            .split([';', '(', ' ', '\t', '\n', '\r'])
            .next()
            .unwrap_or_default()
            != "no"
    };
    if all(lines, "auto-submitted").any(auto)
        || ["x-autoreply", "x-autorespond", "x-auto-reply"]
            .iter()
            .any(|n| first(lines, n).is_some())
    {
        return Some("auto_submitted");
    }
    if all(lines, "precedence").any(|v| BULK.is_match(js::trim(v))) {
        return Some("bulk");
    }
    if ["list-id", "list-unsubscribe", "list-post"]
        .iter()
        .any(|n| first(lines, n).is_some())
    {
        return Some("mailing_list");
    }
    None
}

/// `plainFromAddress`: the one parsed address, when it is a plain
/// `local@domain` written as is in the single raw `From` header.
pub(crate) fn plain_from_address(lines: &[HeaderLine], parsed: &[String]) -> Option<String> {
    static PLAIN: LazyLock<Regex> =
        LazyLock::new(|| rx(r#"^[^\s@"<>()\[\]\\,;:]+@[^\s@"<>()\[\]\\,;:]+$"#));
    let froms: Vec<&str> = all(lines, "from").collect();
    if parsed.len() != 1 || froms.len() != 1 {
        return None;
    }
    let address = js::trim(&parsed[0]);
    if !PLAIN.is_match(address) {
        return None;
    }
    let raw = froms[0].to_lowercase();
    if !raw.contains(&address.to_lowercase()) || raw.contains("=?") {
        return None;
    }
    (!domain_of(address).is_empty()).then(|| address.to_lowercase())
}

// ── Authentication-Results (RFC 8601) ──────────────────────────────

/// `MAX_AUTH_RESULTS_CHARS` (UTF-16 units).
pub(crate) const MAX_AUTH_RESULTS_CHARS: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthResult {
    pub(crate) method: String,
    pub(crate) result: String,
    pub(crate) reason: Option<String>,
    pub(crate) props: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthResults {
    pub(crate) authserv_id: String,
    pub(crate) results: Vec<AuthResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Atom { text: String, joined: bool },
    Quoted { text: String, joined: bool },
    Semi,
    Eq,
}

/// `tokenize`: atoms, quoted strings, `;`, `=`; comments (nested) are
/// space outside quotes. `None` when unbalanced or unterminated.
fn tokenize(value: &str) -> Option<Vec<Token>> {
    let v: Vec<char> = value.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut spaced = true;
    while i < v.len() {
        let c = v[i];
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            i += 1;
            spaced = true;
            continue;
        }
        if c == '(' {
            let mut depth = 0i32;
            while i < v.len() {
                match v[i] {
                    '\\' => i += 1,
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                return None;
            }
            spaced = true;
            continue;
        }
        if c == ')' {
            return None;
        }
        if c == ';' || c == '=' {
            tokens.push(if c == ';' { Token::Semi } else { Token::Eq });
            i += 1;
            spaced = false;
            continue;
        }
        if c == '"' {
            let mut text = String::new();
            let mut closed = false;
            i += 1;
            while i < v.len() {
                let d = v[i];
                if d == '\\' {
                    i += 1;
                    if let Some(&e) = v.get(i) {
                        text.push(e);
                    }
                    i += 1;
                    continue;
                }
                if d == '"' {
                    closed = true;
                    i += 1;
                    break;
                }
                text.push(d);
                i += 1;
            }
            if !closed {
                return None;
            }
            tokens.push(Token::Quoted {
                text,
                joined: !spaced,
            });
            spaced = false;
            continue;
        }
        let mut text = String::new();
        while i < v.len() && !(v[i].is_whitespace() || ";=\"()".contains(v[i])) {
            text.push(v[i]);
            i += 1;
        }
        // Another kind of space, which the grammar does not have.
        if text.is_empty() {
            return None;
        }
        tokens.push(Token::Atom {
            text,
            joined: !spaced,
        });
        spaced = false;
    }
    Some(tokens)
}

static ATOM: LazyLock<Regex> = LazyLock::new(|| rx(r"^[A-Za-z0-9!#$%&'*+\-/=?^_`{|}~.@]+$"));
static METHOD: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^[a-z0-9][a-z0-9_-]*(/[0-9]+)?$"));
static RESULT: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^[a-z0-9_-]+$"));
static PROPERTY: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)^[a-z0-9_-]+\.[a-z0-9_.-]+$"));

/// `authservIdOf`: the id a header was written under (up to the first `;`).
pub(crate) fn authserv_id_of(value: &str) -> Option<String> {
    let head = value.split(';').next().unwrap_or_default();
    match tokenize(head)?.first()? {
        Token::Atom { text, .. } if ATOM.is_match(text) => Some(text.to_lowercase()),
        _ => None,
    }
}

/// A property value: an atom, a quoted string, or a quoted local part
/// joined to `@domain`.
fn read_value(tokens: &[Token], at: &mut usize) -> Option<String> {
    let t = tokens.get(*at)?;
    *at += 1;
    let mut text = match t {
        Token::Atom { text, .. } if ATOM.is_match(text) => text.clone(),
        Token::Quoted { text, .. } => format!("\"{text}\""),
        _ => return None,
    };
    if let (
        Token::Quoted { .. },
        Some(Token::Atom {
            text: after,
            joined: true,
        }),
    ) = (t, tokens.get(*at))
        && after.starts_with('@')
    {
        if !ATOM.is_match(after) {
            return None;
        }
        text.push_str(after);
        *at += 1;
    }
    Some(text)
}

/// `parseAuthenticationResults`: one header value, or `None` off-grammar.
pub(crate) fn parse_authentication_results(value: &str) -> Option<AuthResults> {
    if js::utf16_len(value) > MAX_AUTH_RESULTS_CHARS {
        return None;
    }
    let tokens = tokenize(value)?;
    let mut at = 0usize;
    let Some(Token::Atom { text: id, .. }) = tokens.first() else {
        return None;
    };
    if !ATOM.is_match(id) || id.contains('=') {
        return None;
    }
    at += 1;
    if let Some(Token::Atom { text, .. }) = tokens.get(at)
        && !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
    {
        at += 1;
    }
    let mut results = Vec::new();
    let mut saw_none = false;
    while at < tokens.len() {
        if tokens[at] != Token::Semi {
            return None;
        }
        at += 1;
        let Some(method) = tokens.get(at) else {
            break; // a trailing ";"
        };
        at += 1;
        let Token::Atom { text: method, .. } = method else {
            return None;
        };
        if method.eq_ignore_ascii_case("none") && matches!(tokens.get(at), None | Some(Token::Semi))
        {
            saw_none = true;
            continue;
        }
        if !METHOD.is_match(method) || tokens.get(at) != Some(&Token::Eq) {
            return None;
        }
        at += 1;
        let Some(Token::Atom { text: result, .. }) = tokens.get(at) else {
            return None;
        };
        if !RESULT.is_match(result) {
            return None;
        }
        at += 1;
        let mut entry = AuthResult {
            method: method.split('/').next().unwrap_or_default().to_lowercase(),
            result: result.to_lowercase(),
            reason: None,
            props: HashMap::new(),
        };
        while let Some(t) = tokens.get(at).filter(|t| **t != Token::Semi) {
            let Token::Atom { text: key, .. } = t else {
                return None;
            };
            at += 1;
            if tokens.get(at) != Some(&Token::Eq) {
                return None;
            }
            at += 1;
            let val = read_value(&tokens, &mut at)?;
            let name = key.to_lowercase();
            if name == "reason" {
                entry.reason = Some(val);
            } else if PROPERTY.is_match(&name) && !entry.props.contains_key(&name) {
                entry.props.insert(name, val.to_lowercase());
            } else {
                return None;
            }
        }
        results.push(entry);
    }
    if saw_none && !results.is_empty() {
        return None;
    }
    Some(AuthResults {
        authserv_id: id.to_lowercase(),
        results,
    })
}

/// `authenticationVerdict`: `Ok(authservId)`, or why not.
pub(crate) fn authentication_verdict(
    lines: &[HeaderLine],
    from_domain: &str,
    trusted_ids: &[String],
) -> Result<String, &'static str> {
    let trusted: HashSet<String> = trusted_ids
        .iter()
        .map(|id| js::trim(id).to_lowercase())
        .filter(|id| !id.is_empty())
        .collect();
    let domain = ascii_domain(from_domain);
    if trusted.is_empty() || domain.is_empty() {
        return Err("no_trusted_results");
    }
    let Some(value) = all(lines, "authentication-results")
        .find(|v| authserv_id_of(v).is_some_and(|id| trusted.contains(&id)))
    else {
        return Err("no_trusted_results");
    };
    let header = parse_authentication_results(value).ok_or("unreadable")?;
    let dmarc: Vec<&AuthResult> = header
        .results
        .iter()
        .filter(|r| r.method == "dmarc")
        .collect();
    if dmarc.is_empty() {
        return Err("no_dmarc");
    }
    let pass = dmarc.iter().all(|r| {
        r.result == "pass"
            && ascii_domain(r.props.get("header.from").map_or("", String::as_str)) == domain
    });
    if pass {
        Ok(header.authserv_id)
    } else {
        Err("dmarc_not_pass")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(raw: &str) -> Vec<HeaderLine> {
        header_lines(raw.as_bytes()).expect("well formed")
    }

    #[test]
    fn header_block_unfolds_and_refuses_a_bare_cr() {
        let l = lines("Subject: a\r\n  b\r\nFrom: x@y.de\r\n\r\nBody: no");
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].value, "a b");
        assert!(header_lines(b"From: a@b.de\rBcc: c@d.de\r\n\r\n").is_err());
        assert_eq!(header_block(b"A: 1\n\nbody"), b"A: 1");
    }

    #[test]
    fn loop_guards() {
        let base = "Message-ID: <1@x.de>\r\n";
        let r = |extra: &str, from: &str| {
            loop_reason(&lines(&format!("{base}{extra}")), from, "bot@o.de")
        };
        assert_eq!(
            loop_reason(&lines("From: a@b.de"), "a@b.de", "bot@o.de"),
            Some("no_message_id")
        );
        assert_eq!(r("", "BOT@o.de"), Some("own_address"));
        assert_eq!(r("", "MAILER-DAEMON@x.de"), Some("bounce"));
        assert_eq!(r("Return-Path: <>\r\n", "a@b.de"), Some("bounce"));
        assert_eq!(
            r("Auto-Submitted: auto-replied\r\n", "a@b.de"),
            Some("auto_submitted")
        );
        assert_eq!(r("Auto-Submitted: no (fine)\r\n", "a@b.de"), None);
        assert_eq!(r("Precedence: bulk\r\n", "a@b.de"), Some("bulk"));
        assert_eq!(r("List-Id: <l.x.de>\r\n", "a@b.de"), Some("mailing_list"));
    }

    #[test]
    fn plain_from_needs_the_address_as_written() {
        let one = |h: &str, p: &str| plain_from_address(&lines(h), &[p.to_owned()]);
        assert_eq!(
            one("From: Ann <Ann@X.de>", "Ann@X.de").as_deref(),
            Some("ann@x.de")
        );
        assert_eq!(one("From: =?utf-8?q?a@b.de?= <c@d.de>", "c@d.de"), None);
        assert_eq!(one("From: \"a\"@b.de", "\"a\"@b.de"), None);
        assert_eq!(
            plain_from_address(&lines("From: a@b.de\r\nFrom: c@d.de"), &["a@b.de".into()]),
            None
        );
    }

    #[test]
    fn only_the_topmost_trusted_dmarc_pass_counts() {
        let ids = vec!["mx.example.org".to_owned()];
        let ok = "Authentication-Results: mx.example.org; dkim=pass header.d=b.de; dmarc=pass (p=reject) header.from=b.de\r\n";
        assert_eq!(
            authentication_verdict(&lines(ok), "b.de", &ids).as_deref(),
            Ok("mx.example.org")
        );
        // An untrusted id on top is skipped; a forged trusted one below a failing trusted one is never read.
        let forged = "Authentication-Results: evil.example; dmarc=pass header.from=b.de\r\nAuthentication-Results: mx.example.org; dmarc=fail header.from=b.de\r\nAuthentication-Results: mx.example.org; dmarc=pass header.from=b.de\r\n";
        assert_eq!(
            authentication_verdict(&lines(forged), "b.de", &ids),
            Err("dmarc_not_pass")
        );
        // A sender-chosen quoted local part cannot read as a result.
        let quoted = "Authentication-Results: mx.example.org; spf=pass smtp.mailfrom=\"x;dmarc=pass header.from=b.de\"@evil.example\r\n";
        assert_eq!(
            authentication_verdict(&lines(quoted), "b.de", &ids),
            Err("no_dmarc")
        );
        let unbalanced =
            "Authentication-Results: mx.example.org; dmarc=pass (oops header.from=b.de\r\n";
        assert_eq!(
            authentication_verdict(&lines(unbalanced), "b.de", &ids),
            Err("unreadable")
        );
        assert_eq!(
            authentication_verdict(&lines(ok), "b.de", &[]),
            Err("no_trusted_results")
        );
        let long = format!(
            "Authentication-Results: mx.example.org; dmarc=pass header.from=b.de ({})\r\n",
            "a".repeat(MAX_AUTH_RESULTS_CHARS)
        );
        assert_eq!(
            authentication_verdict(&lines(&long), "b.de", &ids),
            Err("unreadable")
        );
        let none = "Authentication-Results: mx.example.org; none\r\n";
        assert_eq!(
            authentication_verdict(&lines(none), "b.de", &ids),
            Err("no_dmarc")
        );
    }

    #[test]
    fn domains_are_compared_in_ascii() {
        assert_eq!(ascii_domain("Bücher.DE."), "xn--bcher-kva.de");
        assert_eq!(domain_of("a@bad domain"), "");
        assert_eq!(
            message_ids(Some("<a@b> junk <c@d>")),
            vec!["<a@b>", "<c@d>"]
        );
    }
}
