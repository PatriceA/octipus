//! `filterPII` (src/core/agent/pii-filter.ts): the patterns run one after
//! the other over the text the previous ones left, as in Node.

use std::ops::Range;
use std::sync::LazyLock;

use regress::Regex;

/// The redaction types, `PIIRedaction['type']`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiiType {
    Email,
    Phone,
    Ssn,
    CreditCard,
    ApiKey,
    IpAddress,
}

/// Every match of `/[\w.+-]+@[\w.-]+\.\w{2,}/g`, found from the `@` outward.
/// The regex engine retries the local part from each character of a run, so
/// 80 KB of hex or base64 without an `@` took it ten seconds.
fn emails(text: &str) -> Vec<Range<usize>> {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut found = Vec::new();
    let mut from = 0;
    for (at, _) in text.match_indices('@') {
        // The previous match ends before its next `@`, so `from <= at`.
        let local = b[from..at]
            .iter()
            .rev()
            .take_while(|&&c| word(c) || b".+-".contains(&c))
            .count();
        let domain = b[at + 1..]
            .iter()
            .take_while(|&&c| word(c) || b".-".contains(&c))
            .count();
        let domain = &b[at + 1..at + 1 + domain];
        // The last dot with a name before it and two word characters after it.
        let dot = (1..domain.len().saturating_sub(2))
            .rev()
            .find(|&i| domain[i] == b'.' && word(domain[i + 1]) && word(domain[i + 2]));
        if let (1.., Some(dot)) = (local, dot) {
            let tld = domain[dot + 1..].iter().take_while(|&&c| word(c)).count();
            from = at + 1 + dot + 1 + tld;
            found.push(at - local..from);
        }
    }
    found
}

/// The patterns after the e-mail one, in order.
#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
static PATTERNS: LazyLock<Vec<(PiiType, Regex, &'static str)>> = LazyLock::new(|| {
    let re = |p: &str, f: &str| Regex::with_flags(p, f).expect("PII pattern");
    vec![
        (
            PiiType::Phone,
            re(
                r"(?:\+?\d{1,3}[-.\s]?)?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}",
                "g",
            ),
            "[PHONE]",
        ),
        (PiiType::Ssn, re(r"\b\d{3}-\d{2}-\d{4}\b", "g"), "[SSN]"),
        (
            PiiType::CreditCard,
            re(r"\b(?:\d{4}[-\s]?){3}\d{4}\b", "g"),
            "[CREDIT_CARD]",
        ),
        (
            PiiType::ApiKey,
            re(
                r"(?:sk|pk|api[_-]?key|token|secret|password|bearer)[-=:\s]+[a-zA-Z0-9_/+.-]{20,}",
                "gi",
            ),
            "[API_KEY]",
        ),
        (PiiType::ApiKey, re(r"\b[a-f0-9]{32,}\b", "gi"), "[SECRET]"),
        (
            PiiType::IpAddress,
            re(
                r"\b(?:(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\.){3}(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\b",
                "g",
            ),
            "[IP_ADDRESS]",
        ),
    ]
});

/// One redaction (`PIIRedaction`): the masked original, its replacement and
/// its UTF-16 span in the text the pattern ran over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    pub kind: PiiType,
    pub original: String,
    pub replacement: &'static str,
    pub position: (usize, usize),
}

/// `maskValue`: first and last two characters, `***` between; short values `***`.
fn mask(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if value.encode_utf16().count() < 6 || chars.len() < 6 {
        return "***".into();
    }
    format!(
        "{}***{}",
        chars[..2].iter().collect::<String>(),
        chars[chars.len() - 2..].iter().collect::<String>()
    )
}

/// `text` with every match replaced, each one noted in `redactions`.
fn redact(
    text: &str,
    matches: impl Iterator<Item = Range<usize>>,
    kind: PiiType,
    replacement: &'static str,
    redactions: &mut Vec<Redaction>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut utf16 = 0;
    for r in matches {
        out.push_str(&text[last..r.start]);
        out.push_str(replacement);
        let start = utf16 + text[last..r.start].encode_utf16().count();
        utf16 = start + text[r.clone()].encode_utf16().count();
        redactions.push(Redaction {
            kind,
            original: mask(&text[r.clone()]),
            replacement,
            position: (start, utf16),
        });
        last = r.end;
    }
    out.push_str(&text[last..]);
    out
}

/// `filterPII`: the filtered text and every redaction, in order.
#[must_use]
pub fn filter_pii_detailed(text: &str) -> (String, Vec<Redaction>) {
    let mut redactions = Vec::new();
    let mut filtered = redact(
        text,
        emails(text).into_iter(),
        PiiType::Email,
        "[EMAIL]",
        &mut redactions,
    );
    for (kind, re, replacement) in PATTERNS.iter() {
        let matches = re.find_iter(&filtered).map(|m| m.range());
        filtered = redact(&filtered, matches, *kind, replacement, &mut redactions);
    }
    (filtered, redactions)
}

/// The filtered text and the type of every redaction, in order.
#[must_use]
pub fn filter_pii(text: &str) -> (String, Vec<PiiType>) {
    let (filtered, redactions) = filter_pii_detailed(text);
    (filtered, redactions.into_iter().map(|r| r.kind).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_in_nodes_order() {
        let (text, types) =
            filter_pii("mail a.b@x.io, call +1 555-123-4567, key sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(text, "mail [EMAIL], call [PHONE], key [API_KEY]");
        assert_eq!(types, [PiiType::Email, PiiType::Phone, PiiType::ApiKey]);
        assert_eq!(filter_pii("SSN 123-45-6789").1, [PiiType::Ssn]);
        let (_, r) = filter_pii_detailed("mail a.b@x.io");
        assert_eq!(
            (r[0].original.as_str(), r[0].replacement, r[0].position),
            ("a.***io", "[EMAIL]", (5, 13))
        );
        assert_eq!(
            filter_pii("card 4111 1111 1111 1111").1,
            [PiiType::CreditCard]
        );
        assert_eq!(filter_pii("nothing here").1, []);
    }

    /// The scanner against Node's pattern, over every short string of the
    /// characters that decide a match.
    #[test]
    fn emails_match_nodes_pattern() {
        let re = Regex::with_flags(r"[\w.+-]+@[\w.-]+\.\w{2,}", "g").unwrap();
        let alphabet = ['a', '.', '@', '-', '+', 'é'];
        let mut checked = 0;
        for len in 0..=7_u32 {
            for mut n in 0..alphabet.len().pow(len) {
                let mut text = String::new();
                for _ in 0..len {
                    text.push(alphabet[n % alphabet.len()]);
                    n /= alphabet.len();
                }
                let node: Vec<_> = re.find_iter(&text).map(|m| m.range()).collect();
                assert_eq!(emails(&text), node, "{text:?}");
                checked += node.len();
            }
        }
        assert!(checked > 100, "{checked}");
        let two = "é a@b.cc@d.ee x@y.zz9_-";
        let node: Vec<_> = re.find_iter(two).map(|m| m.range()).collect();
        assert_eq!(emails(two), node);
    }

    /// A megabyte without a break, and many matches, stay linear.
    #[test]
    fn long_text_is_filtered_quickly() {
        let started = std::time::Instant::now();
        let hex = "0a".repeat(500_000);
        assert_eq!(filter_pii(&hex).0, "[SECRET]");
        let blob = "aZ-".repeat(300_000);
        assert_eq!(filter_pii(&blob).0, blob);
        let (_, many) = filter_pii_detailed(&"é a@b.io ".repeat(20_000));
        assert_eq!(many.len(), 20_000);
        assert_eq!(many[19_999].position, (179_993, 179_999));
        // Seconds in a debug build; the old pattern needed hours.
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }
}
