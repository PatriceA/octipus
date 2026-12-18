//! What an answer did with the context hooks' blocks
//! (`src/core/context-hooks/measure.ts`): which recall passages it used
//! (`usedPassages`) and which injected sources it named (`citedItems`).
//! Measurement only: a turn record's numbers, never a decision.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

/// `LONG_WORD`, `STEM`, `HANGUL_WORD`, `HANGUL_STEM`, `UNSPACED_RUN`,
/// `WEAK_TOKENS_NEEDED`, `MAX_MEASURED_CHARS`, `MIN_TITLE_CHARS`.
const LONG_WORD: usize = 8;
const STEM: usize = 7;
const HANGUL_WORD: usize = 4;
const HANGUL_STEM: usize = 3;
const UNSPACED_RUN: usize = 8;
const WEAK_TOKENS_NEEDED: usize = 2;
const MAX_MEASURED_CHARS: usize = 20_000;
const MIN_TITLE_CHARS: usize = 4;

const COMMON_LONG_WORDS: &[&str] = &[
    "information",
    "everything",
    "something",
    "anything",
    "important",
    "different",
    "following",
    "including",
    "available",
    "question",
    "questions",
    "possible",
    "actually",
    "probably",
    "business",
    "together",
    "additional",
    "according",
    "currently",
    "generally",
    "specific",
    "specifically",
    "required",
    "provided",
    "however",
    "therefore",
    "otherwise",
    "although",
    "basically",
    "customer",
    "customers",
    "document",
    "documents",
    "knowledge",
    "recalled",
    "retrieved",
    "mentioned",
    "necessary",
    "understand",
    "regarding",
    "whatever",
    "whenever",
    "yourself",
    "themselves",
    "complete",
    "completed",
];

#[allow(clippy::expect_used)] // Static patterns, exercised by the tests below.
fn re(p: &str) -> Regex {
    Regex::new(p).expect("valid measure regex")
}

#[allow(clippy::expect_used)] // Static pattern, exercised by the tests below.
static TOKEN: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::with_flags(
        "[\\p{L}\\p{N}](?:[\\p{L}\\p{M}\\p{N}\u{200C}\u{200D}]|[.,:/'_-](?=[\\p{L}\\p{N}]))*",
        "u",
    )
    .expect("valid token regex")
});
static UNSPACED: LazyLock<Regex> =
    LazyLock::new(|| re(r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Thai}\p{Lao}\p{Khmer}\p{Myanmar}]+"));
static DIGIT: LazyLock<Regex> = LazyLock::new(|| re(r"\p{Nd}"));
static LETTER: LazyLock<Regex> = LazyLock::new(|| re(r"\p{L}"));
static NUMERIC: LazyLock<Regex> = LazyLock::new(|| re(r"^[\p{Nd}.,:/'_-]+$"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:19|20)[0-9][0-9]$"));
static HANGUL: LazyLock<Regex> = LazyLock::new(|| re(r"^\p{Hangul}+$"));
static CLOCK: LazyLock<Regex> = LazyLock::new(|| re(r"^([0-9]{1,2}):([0-9]{2})(?::([0-9]{2}))?$"));
static LIST_NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]{1,3}$"));
static WORD_CHAR: LazyLock<Regex> = LazyLock::new(|| re(r"[\p{L}\p{M}\p{N}]"));
static FILE_EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.(md|markdown|txt|pdf|docx?)$"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));

/// `prep`: NFC, lower case, typographic apostrophes straightened.
fn prep(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .to_lowercase()
        .replace('’', "'")
}

/// `measured`: the answer's first `MAX_MEASURED_CHARS` (UTF-16 units).
fn measured(answer: &str) -> String {
    if answer.encode_utf16().count() <= MAX_MEASURED_CHARS {
        return answer.to_owned();
    }
    String::from_utf16_lossy(
        &answer
            .encode_utf16()
            .take(MAX_MEASURED_CHARS)
            .collect::<Vec<_>>(),
    )
}

fn is_unspaced(c: char) -> bool {
    UNSPACED.is_match(c.encode_utf8(&mut [0; 4]))
}

fn digit_count(s: &str) -> usize {
    DIGIT.find_iter(s).count()
}

/// `canonicalNumber`: a number with thousands groups and a decimal mark in
/// one form (`1,234.50` and `1.234,5` → `1234.5`), or `None` when its marks
/// are not one number's.
fn canonical_number(token: &str) -> Option<String> {
    let mut groups = vec![String::new()];
    let mut marks = Vec::new();
    for c in token.chars() {
        if matches!(c, '.' | ',' | '\'' | '_') {
            marks.push(c);
            groups.push(String::new());
        } else if let Some(g) = groups.last_mut() {
            g.push(c);
        }
    }
    if marks.is_empty() {
        return Some(token.to_owned());
    }
    let len = |g: &String| g.encode_utf16().count();
    let (mut int_groups, mut int_marks, mut frac) = (&groups[..], &marks[..], String::new());
    let last = marks[marks.len() - 1];
    let tail = &groups[groups.len() - 1];
    let decimal = matches!(last, '.' | ',')
        && !marks[..marks.len() - 1].contains(&last)
        && (len(tail) <= 2 || (marks.len() == 1 && len(tail) >= 4));
    if decimal {
        int_groups = &groups[..groups.len() - 1];
        int_marks = &marks[..marks.len() - 1];
        tail.trim_end_matches('0').clone_into(&mut frac);
    }
    if let Some(first) = int_marks.first() {
        if int_marks.iter().any(|m| m != first) {
            return None;
        }
        if !(1..=3).contains(&len(&int_groups[0])) || int_groups[1..].iter().any(|g| len(g) != 3) {
            return None;
        }
    }
    let int = int_groups.concat();
    Some(if frac.is_empty() {
        int
    } else {
        format!("{int}.{frac}")
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strength {
    Strong,
    Weak,
}

struct Token {
    key: Option<String>,
    kind: Option<Strength>,
    stem: Option<String>,
}

fn plain(key: String, kind: Option<Strength>) -> Token {
    Token {
        key: Some(key),
        kind,
        stem: None,
    }
}

fn number_token(token: &str, percent: bool) -> Token {
    if let Some(c) = CLOCK.captures(token) {
        let hour: u32 = c[1].parse().unwrap_or(99);
        let minute: u32 = c[2].parse().unwrap_or(99);
        if hour < 24 && minute < 60 {
            let seconds = c.get(3).map(|m| m.as_str());
            let quarter = minute.is_multiple_of(15) && seconds.is_none_or(|s| s == "00");
            let key = format!(
                "{hour}:{}{}",
                &c[2],
                seconds.map_or_else(String::new, |s| format!(":{s}"))
            );
            return plain(key, (!quarter).then_some(Strength::Strong));
        }
    }
    let value = if token.contains([':', '/', '-']) {
        None
    } else {
        canonical_number(token)
    };
    let Some(value) = value else {
        let digits = digit_count(token);
        return plain(token.to_owned(), strength(digits));
    };
    if percent {
        let round = !value.contains('.') && value.parse::<f64>().is_ok_and(|n| n % 5.0 == 0.0);
        return plain(format!("{value}%"), (!round).then_some(Strength::Weak));
    }
    let kind = if YEAR.is_match(&value) {
        Some(Strength::Weak)
    } else {
        strength(digit_count(&value))
    };
    plain(value, kind)
}

fn strength(digits: usize) -> Option<Strength> {
    match digits {
        0 | 1 => None,
        2 => Some(Strength::Weak),
        _ => Some(Strength::Strong),
    }
}

/// The `n` characters after byte `at`, and up to `n` before it.
fn after(s: &str, at: usize, n: usize) -> String {
    s[at..].chars().take(n).collect()
}

fn before(s: &str, at: usize, n: usize) -> String {
    let chars: Vec<char> = s[..at].chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

/// `LIST_LEAD`: only list punctuation since the line (or the window) began.
fn list_lead(prefix: &str) -> bool {
    let line = prefix.rsplit('\n').next().unwrap_or_default();
    line.chars()
        .all(|c| matches!(c, ' ' | '\t' | '-' | '*' | '•' | '>' | '#' | '('))
}

fn tokens(text: &str) -> Vec<Token> {
    let spaced = UNSPACED.replace_all(text, " ");
    let mut out = Vec::new();
    for m in TOKEN.find_iter(&spaced) {
        let (start, end) = (m.range().start, m.range().end);
        let token = &spaced[start..end];
        let chars: Vec<char> = token.chars().collect();
        if NUMERIC.is_match(token) {
            let next = after(&spaced, end, 2);
            let mut next_chars = next.chars();
            let ends_item = matches!(next_chars.next(), Some('.' | ')' | ':'))
                && next_chars.next().is_none_or(char::is_whitespace);
            if LIST_NUMBER.is_match(token) && ends_item && list_lead(&before(&spaced, start, 40)) {
                out.push(Token {
                    key: None,
                    kind: None,
                    stem: None,
                });
                continue;
            }
            let trimmed = next.trim_start_matches(char::is_whitespace);
            let percent = next.starts_with('%')
                || (next.chars().next().is_some_and(char::is_whitespace)
                    && trimmed.starts_with('%'));
            out.push(number_token(token, percent));
        } else if digit_count(token) > 0 {
            let kind = (chars.len() >= 4 && LETTER.is_match(token)).then_some(Strength::Strong);
            out.push(plain(token.to_owned(), kind));
        } else {
            let hangul = HANGUL.is_match(token);
            let (stem_len, word_len) = if hangul {
                (HANGUL_STEM, HANGUL_WORD)
            } else {
                (STEM, LONG_WORD)
            };
            let stem = (chars.len() >= stem_len).then(|| {
                format!(
                    "{}:{}",
                    if hangul { "h" } else { "w" },
                    chars[..stem_len].iter().collect::<String>()
                )
            });
            let distinct = chars.len() >= word_len
                && if hangul {
                    !matches!(chars.last(), Some('다' | '요'))
                } else {
                    !COMMON_LONG_WORDS.contains(&token)
                };
            out.push(Token {
                key: Some(match (&stem, distinct) {
                    (Some(stem), true) => stem.clone(),
                    _ => token.to_owned(),
                }),
                kind: distinct.then_some(Strength::Weak),
                stem,
            });
        }
    }
    out
}

fn keys_of(text: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    for t in tokens(text) {
        keys.extend(t.key);
        keys.extend(t.stem);
    }
    keys
}

fn shared_unspaced_run(excerpt: &str, answer: &str, query: &str) -> bool {
    UNSPACED.find_iter(excerpt).any(|run| {
        let chars: Vec<char> = run.as_str().chars().collect();
        chars.windows(UNSPACED_RUN).any(|w| {
            let window: String = w.iter().collect();
            answer.contains(&window) && !query.contains(&window)
        })
    })
}

struct Answer {
    text: String,
    keys: HashSet<String>,
}

fn measure_answer(answer: &str) -> Answer {
    let text = prep(&measured(answer));
    let keys = keys_of(&text);
    Answer { text, keys }
}

fn used_in(answer: &Answer, excerpt: &str, query: &str) -> bool {
    if answer.text.trim().is_empty() || excerpt.trim().is_empty() {
        return false;
    }
    let (excerpt, query) = (prep(excerpt), prep(query));
    if shared_unspaced_run(&excerpt, &answer.text, &query) {
        return true;
    }
    let in_query = keys_of(&query);
    let mut weak = HashSet::new();
    for e in tokens(&excerpt) {
        let (Some(kind), Some(key)) = (e.kind, e.key) else {
            continue;
        };
        if !answer.keys.contains(&key) || in_query.contains(&key) {
            continue;
        }
        if kind == Strength::Strong {
            return true;
        }
        weak.insert(key);
        if weak.len() >= WEAK_TOKENS_NEEDED {
            return true;
        }
    }
    false
}

/// `usedPassages`: how many of the shown passages (excerpt, query) the
/// answer repeats distinctive content of that the query did not hold.
pub(crate) fn used_passages(answer: &str, passages: &[(String, String)]) -> usize {
    let read = measure_answer(answer);
    passages
        .iter()
        .filter(|(excerpt, query)| used_in(&read, excerpt, query))
        .count()
}

fn normal(text: &str) -> String {
    SPACES.replace_all(&prep(text), " ").into_owned()
}

fn bare_title(title: &str) -> String {
    FILE_EXTENSION
        .replace(&normal(title.trim()), "")
        .trim()
        .to_owned()
}

fn word_char(c: Option<char>) -> bool {
    c.is_some_and(|c| WORD_CHAR.is_match(c.encode_utf8(&mut [0; 4])))
}

fn names_bare(hay: &str, bare: &str) -> bool {
    let chars: Vec<char> = bare.chars().collect();
    let (Some(&first), Some(&last)) = (chars.first(), chars.last()) else {
        return false;
    };
    if chars.len() < MIN_TITLE_CHARS {
        return false;
    }
    let (needs_before, needs_after) = (!is_unspaced(first), !is_unspaced(last));
    hay.match_indices(bare).any(|(at, _)| {
        !(needs_before && word_char(hay[..at].chars().next_back())
            || needs_after && word_char(hay[at + bare.len()..].chars().next()))
    })
}

fn title_in_query(bare: &str, query: &str) -> bool {
    if query.trim().is_empty() {
        return false;
    }
    let q = normal(query);
    let runs: Vec<&str> = UNSPACED.find_iter(bare).map(|m| m.as_str()).collect();
    if runs.iter().any(|run| !q.contains(run)) {
        return false;
    }
    let in_query = keys_of(&q);
    let words = tokens(bare);
    (!runs.is_empty() || !words.is_empty())
        && words.iter().all(|t| {
            t.key.as_ref().is_some_and(|k| in_query.contains(k))
                || t.stem.as_ref().is_some_and(|s| in_query.contains(s))
        })
}

/// `citedItems`: the items the response names by title (a title that only
/// repeats the query is not counted), id or source id.
pub(crate) fn cited_items(
    response: &str,
    items: &[(String, String, String)],
    query: &str,
) -> usize {
    if response.is_empty() {
        return 0;
    }
    let hay = normal(&measured(response));
    items
        .iter()
        .filter(|(id, source_id, title)| {
            let bare = bare_title(title);
            (names_bare(&hay, &bare) && !title_in_query(&bare, query))
                || hay.contains(&id.to_lowercase())
                || hay.contains(&source_id.to_lowercase())
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(answer: &str, excerpt: &str, query: &str) -> bool {
        used_passages(answer, &[(excerpt.into(), query.into())]) == 1
    }

    #[test]
    fn numbers_take_one_form() {
        assert_eq!(canonical_number("1,234.50").as_deref(), Some("1234.5"));
        assert_eq!(canonical_number("1.234,5").as_deref(), Some("1234.5"));
        assert_eq!(canonical_number("12,34,567"), None);
        assert_eq!(canonical_number("2024").as_deref(), Some("2024"));
    }

    #[test]
    fn a_passage_counts_as_used_on_distinctive_content_not_in_the_query() {
        let excerpt = "The enterprise plan costs 4,950 EUR per year and includes onboarding.";
        assert!(used(
            "It is 4950 EUR a year.",
            excerpt,
            "What does enterprise cost?"
        ));
        // The number was in the question: repeating it proves nothing.
        assert!(!used("It is 4950 EUR.", excerpt, "Is it 4950?"));
        // Two weak tokens (long words) together count; one does not.
        assert!(used("Enterprise includes onboarding.", excerpt, "Tell me"));
        assert!(!used("Onboarding is nice.", excerpt, "Tell me"));
        // Numbered list markers and round quarter times are not evidence.
        assert!(!used("1. yes", "1. step", "x"));
        assert!(used(
            "We meet at 10:37.",
            "Standup is at 10:37 daily.",
            "When?"
        ));
        assert!(!used(
            "We meet at 10:30.",
            "Standup is at 10:30 daily.",
            "When?"
        ));
        assert!(!used("", excerpt, "q"));
    }

    #[test]
    fn titles_count_when_named_but_not_when_only_the_query_named_them() {
        let items = [(
            "a1b2".to_owned(),
            "note:a1b2".to_owned(),
            "Pricing Policy.md".to_owned(),
        )];
        assert_eq!(cited_items("See the note Pricing Policy.", &items, ""), 1);
        assert_eq!(
            cited_items("See the note Pricing Policy.", &items, "pricing policy?"),
            0
        );
        assert_eq!(cited_items("Repricing Policyx", &items, ""), 0);
        assert_eq!(cited_items("from note:a1b2", &items, ""), 1);
        assert_eq!(cited_items("", &items, ""), 0);
    }
}
