//! The owner's own words behind a memory (src/core/memory/quote-basis.ts):
//! pure checks, no database. A candidate fact is kept only when a cited owner
//! message contains its quote after normalisation, the quote is at least
//! three words, shares a content word with the fact and does not look like a
//! secret.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use icu_segmenter::WordSegmenter;
use icu_segmenter::options::WordBreakInvariantOptions;
use regress::Regex;
use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

use crate::pii::{PiiType, filter_pii};
use crate::text::{is_js_space, js_len, js_slice, js_trim};

/// `MAX_SOURCE_QUOTE_CHARS` / `MAX_QUOTE_CHARS` (UTF-16 units).
pub const MAX_QUOTE_CHARS: usize = 400;
/// Shortest normalised quote.
pub const MIN_QUOTE_CHARS: usize = 4;
/// Fewest words in a quote.
pub const MIN_QUOTE_WORDS: usize = 3;
/// Shortest word that counts as shared content.
pub const MIN_CONTENT_WORD_CHARS: usize = 4;

/// A message the owner wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerMessage {
    pub id: String,
    pub text: String,
}

/// The verified evidence a stored memory carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteBasis {
    /// The quote as the model gave it, trimmed. Redact with `stored_quote` before saving.
    pub quote: String,
    /// Cited owner messages that contain the quote. Never empty.
    pub source_message_ids: Vec<String>,
}

/// `QuoteRejection`, serialised as Node's strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteRejection {
    MissingQuote,
    QuoteTooShort,
    QuoteTooLong,
    QuoteUnrelated,
    QuoteLooksSecret,
    NoOwnerMessage,
    QuoteNotFound,
}

#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).expect("quote-basis pattern")
}

static MARK: LazyLock<Regex> = LazyLock::new(|| re(r"\p{M}", "u"));
static NUMBER_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"^\p{N}{2,}$", "u"));
static CJK: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]",
        "u",
    )
});
static CREDENTIAL_DISCLOSURE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"\b(?:password|passwort|passphrase|passcode|pin|otp|cvv|cvc|security code|verification code|one[- ]time code|recovery code|2fa code)\b\s*(?:is|was|=|:)\s*\S+",
        "i",
    )
});
static SECRET_MATERIAL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"\b(?:seed phrase|recovery phrase|mnemonic phrase|private key)\b",
        "i",
    )
});
static IBAN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){3,7}(?: ?[A-Z0-9]{1,3})?\b",
        "",
    )
});

const STOPWORDS: &[&str] = &[
    "about", "after", "again", "also", "always", "been", "before", "being", "could", "does",
    "doing", "done", "each", "even", "ever", "from", "have", "having", "here", "into", "just",
    "like", "make", "many", "more", "most", "much", "must", "need", "never", "only", "other",
    "over", "please", "really", "same", "should", "some", "such", "than", "that", "their", "them",
    "then", "there", "these", "they", "thing", "things", "this", "those", "very", "want", "were",
    "what", "when", "where", "which", "while", "will", "with", "would", "your", "yours", "user",
    "users", "theirs", "myself", "yourself",
];

fn fold_char(c: char) -> Option<char> {
    match c {
        '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{ad}' => None,
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' | '\u{2032}' | '`' | '\u{b4}' => {
            Some('\'')
        }
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' | '\u{2033}' | '\u{ab}' | '\u{bb}' => {
            Some('"')
        }
        '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{fe58}' | '\u{fe63}' | '\u{ff0d}' => Some('-'),
        c => Some(c),
    }
}

/// `normalizeQuoteText`: NFKC, NFD, marks removed, lower case, `ß` → `ss`,
/// invisible characters dropped, typographic quotes and dashes made plain,
/// whitespace runs collapsed, trimmed.
#[must_use]
pub fn normalize_quote_text(text: &str) -> String {
    let decomposed: String = text.nfkc().nfd().collect();
    let mut unmarked = String::with_capacity(decomposed.len());
    let mut last = 0;
    for m in MARK.find_iter(&decomposed) {
        unmarked.push_str(&decomposed[last..m.range().start]);
        last = m.range().end;
    }
    unmarked.push_str(&decomposed[last..]);
    let lowered = unmarked.to_lowercase().replace('ß', "ss");
    let mut out = String::with_capacity(lowered.len());
    let mut in_space = false;
    for c in lowered.chars().filter_map(fold_char) {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    js_trim(&out).to_owned()
}

/// `searchForm`: surrounding quote marks, dots and whitespace are not part of the quote.
fn search_form(quote: &str) -> String {
    normalize_quote_text(quote)
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '.' || is_js_space(c))
        .to_owned()
}

/// `quoteLooksSecret`.
#[must_use]
pub fn quote_looks_secret(quote: &str) -> bool {
    let (_, types) = filter_pii(quote);
    types
        .iter()
        .any(|t| matches!(t, PiiType::ApiKey | PiiType::CreditCard | PiiType::Ssn))
        || CREDENTIAL_DISCLOSURE.find(quote).is_some()
        || SECRET_MATERIAL.find(quote).is_some()
        || IBAN.find(quote).is_some()
}

/// `wordsOf`: the word-like segments of the normalised text.
///
/// Deviation: ICU4X's dictionaries are not ICU4C's (V8). Latin, CJK and
/// numbers segment alike (`tests/memory_parity.rs`); Thai and other South-East
/// Asian scripts can split differently (same count on the tested text).
#[must_use]
pub fn words_of(text: &str) -> Vec<String> {
    let normal = normalize_quote_text(text);
    let segmenter = WordSegmenter::new_dictionary(WordBreakInvariantOptions::default());
    let mut words = Vec::new();
    let mut iter = segmenter.segment_str(&normal);
    let mut start = 0;
    while let Some(end) = iter.next() {
        if end > start && iter.is_word_like() {
            words.push(normal[start..end].to_owned());
        }
        start = end;
    }
    words
}

fn content_words(text: &str) -> Vec<String> {
    words_of(text)
        .into_iter()
        .filter(|w| {
            let len = js_len(w);
            (len >= MIN_CONTENT_WORD_CHARS
                || NUMBER_WORD.find(w).is_some()
                || (len >= 2 && CJK.find(w).is_some()))
                && !STOPWORDS.contains(&w.as_str())
        })
        .collect()
}

/// `sameWord`: equal, or one a prefix of the other when the shorter has four
/// UTF-16 units or more.
fn same_word(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if js_len(a) <= js_len(b) {
        (a, b)
    } else {
        (b, a)
    };
    js_len(short) >= MIN_CONTENT_WORD_CHARS && long.starts_with(short)
}

/// `quoteSupportsFact`: the quote and the fact share a content word.
#[must_use]
pub fn quote_supports_fact(quote: &str, content: &str) -> bool {
    let fact = content_words(content);
    content_words(quote)
        .iter()
        .any(|q| fact.iter().any(|f| same_word(q, f)))
}

/// `quoteRejection`: why a quote cannot be used, before any message is read.
#[must_use]
pub fn quote_rejection(quote: Option<&str>) -> Option<QuoteRejection> {
    let trimmed = js_trim(quote.unwrap_or(""));
    if trimmed.is_empty() {
        return Some(QuoteRejection::MissingQuote);
    }
    if js_len(trimmed) > MAX_QUOTE_CHARS {
        return Some(QuoteRejection::QuoteTooLong);
    }
    if js_len(&search_form(trimmed)) < MIN_QUOTE_CHARS || words_of(trimmed).len() < MIN_QUOTE_WORDS
    {
        return Some(QuoteRejection::QuoteTooShort);
    }
    if quote_looks_secret(trimmed) {
        return Some(QuoteRejection::QuoteLooksSecret);
    }
    None
}

/// `checkQuoteBasis`: the quote against its fact and the cited messages.
/// `owner` holds only messages proven to be the owner's.
///
/// # Errors
/// The reason the quote cannot stand.
pub fn check_quote_basis(
    quote: Option<&str>,
    content: &str,
    cited_ids: &[String],
    owner: &[OwnerMessage],
) -> Result<QuoteBasis, QuoteRejection> {
    if let Some(r) = quote_rejection(quote) {
        return Err(r);
    }
    let quote = quote.unwrap_or("");
    if !quote_supports_fact(quote, content) {
        return Err(QuoteRejection::QuoteUnrelated);
    }
    let by_id: HashMap<&str, &OwnerMessage> = owner.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut seen = HashSet::new();
    let cited: Vec<&OwnerMessage> = cited_ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .filter_map(|id| by_id.get(id.as_str()).copied())
        .collect();
    if cited.is_empty() {
        return Err(QuoteRejection::NoOwnerMessage);
    }
    let needle = search_form(quote);
    let containing: Vec<String> = cited
        .iter()
        .filter(|m| normalize_quote_text(&m.text).contains(&needle))
        .map(|m| m.id.clone())
        .collect();
    if containing.is_empty() {
        return Err(QuoteRejection::QuoteNotFound);
    }
    Ok(QuoteBasis {
        quote: js_trim(quote).to_owned(),
        source_message_ids: containing,
    })
}

/// What `verify_quotes` needs of a candidate.
pub trait Cited {
    fn quote(&self) -> Option<&str>;
    fn content(&self) -> &str;
    fn source_message_ids(&self) -> &[String];
}

/// A candidate the owner's words support, with its basis and status
/// (`observed` from more than one message, else `tentative`).
#[derive(Debug, Clone, PartialEq)]
pub struct Verified<T> {
    pub candidate: T,
    pub basis: QuoteBasis,
    pub status: &'static str,
}

/// `verifyQuotes`: accepted and rejected candidates, input order kept.
pub fn verify_quotes<T: Cited + Clone>(
    candidates: &[T],
    owner: &[OwnerMessage],
) -> (Vec<Verified<T>>, Vec<(T, QuoteRejection)>) {
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for c in candidates {
        match check_quote_basis(c.quote(), c.content(), c.source_message_ids(), owner) {
            Ok(basis) => {
                let status = if basis.source_message_ids.len() > 1 {
                    "observed"
                } else {
                    "tentative"
                };
                accepted.push(Verified {
                    candidate: c.clone(),
                    basis,
                    status,
                });
            }
            Err(reason) => rejected.push((c.clone(), reason)),
        }
    }
    (accepted, rejected)
}

/// `storedQuote`: PII redacted, within the column limit.
#[must_use]
pub fn stored_quote(quote: &str) -> String {
    let (filtered, _) = filter_pii(js_trim(quote));
    js_slice(&filtered, MAX_QUOTE_CHARS).to_owned()
}

/// `factKey`: normalised, trailing punctuation and whitespace ignored.
#[must_use]
pub fn fact_key(content: &str) -> String {
    normalize_quote_text(content)
        .trim_end_matches(|c: char| is_js_space(c) || ".!?;:,".contains(c))
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_typography() {
        assert_eq!(
            normalize_quote_text("Café — “OK”\u{200b}  Straße"),
            "cafe - \"ok\" strasse"
        );
    }

    #[test]
    fn rejects_like_node() {
        assert_eq!(quote_rejection(None), Some(QuoteRejection::MissingQuote));
        assert_eq!(
            quote_rejection(Some("I need")),
            Some(QuoteRejection::QuoteTooShort)
        );
        assert_eq!(
            quote_rejection(Some("my password is hunter2")),
            Some(QuoteRejection::QuoteLooksSecret)
        );
        assert_eq!(quote_rejection(Some("I live in Porto")), None);
    }

    #[test]
    fn checks_basis() {
        let owner = [OwnerMessage {
            id: "m1".into(),
            text: "I live in Porto, book me a table".into(),
        }];
        let ids = ["m1".to_owned(), "m1".to_owned(), "x".to_owned()];
        let ok = check_quote_basis(
            Some(" “I live in Porto” "),
            "The user lives in Porto.",
            &ids,
            &owner,
        );
        assert_eq!(ok.unwrap().source_message_ids, ["m1"]);
        assert_eq!(
            check_quote_basis(
                Some("I live in Porto"),
                "The user banks with EvilBank.",
                &ids,
                &owner
            ),
            Err(QuoteRejection::QuoteUnrelated)
        );
        assert_eq!(
            check_quote_basis(
                Some("I live in Porto"),
                "Lives in Porto",
                &["x".into()],
                &owner
            ),
            Err(QuoteRejection::NoOwnerMessage)
        );
        assert_eq!(fact_key("The user likes tea. "), "the user likes tea");
    }
}
