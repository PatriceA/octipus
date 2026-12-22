//! `filterPII` (src/core/agent/pii-filter.ts): the patterns run one after
//! the other over the text the previous ones left, as in Node.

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

#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
static PATTERNS: LazyLock<Vec<(PiiType, Regex, &'static str)>> = LazyLock::new(|| {
    let re = |p: &str, f: &str| Regex::with_flags(p, f).expect("PII pattern");
    vec![
        (
            PiiType::Email,
            re(r"[\w.+-]+@[\w.-]+\.\w{2,}", "g"),
            "[EMAIL]",
        ),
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

/// `filterPII`: the filtered text and every redaction, in order.
#[must_use]
pub fn filter_pii_detailed(text: &str) -> (String, Vec<Redaction>) {
    let mut filtered = text.to_owned();
    let mut redactions = Vec::new();
    for (kind, re, replacement) in PATTERNS.iter() {
        let mut out = String::with_capacity(filtered.len());
        let mut last = 0;
        for m in re.find_iter(&filtered) {
            let r = m.range();
            out.push_str(&filtered[last..r.start]);
            out.push_str(replacement);
            let start = filtered[..r.start].encode_utf16().count();
            redactions.push(Redaction {
                kind: *kind,
                original: mask(&filtered[r.clone()]),
                replacement,
                position: (start, start + filtered[r.clone()].encode_utf16().count()),
            });
            last = r.end;
        }
        out.push_str(&filtered[last..]);
        filtered = out;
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
}
