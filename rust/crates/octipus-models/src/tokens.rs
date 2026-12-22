//! Token estimation for budgets and compaction, ported from
//! `src/utils/token-count.ts`: the `o200k_base` BPE (js-tiktoken there,
//! tiktoken-rs here) with a chars/4 fallback. Provider `usage` stays the
//! ground truth for billing.
//!
//! Node works on UTF-16 strings, so lengths, the long-run split and the
//! fallback count are in UTF-16 code units. A 256-unit piece of a long run can
//! end inside a surrogate pair; js-tiktoken encodes the lone half as U+FFFD,
//! and so does this port (`String::from_utf16_lossy`).

use std::sync::LazyLock;

use tiktoken_rs::CoreBPE;

/// Lazily built once; `None` when the vocabulary cannot load (Node then counts
/// chars/4 as well).
static ENCODER: LazyLock<Option<CoreBPE>> = LazyLock::new(|| tiktoken_rs::o200k_base().ok());

/// `o200k_base`'s special tokens. js-tiktoken's `encode` throws on any of them
/// (`disallowedSpecial = "all"`); `estimate_tokens` then falls back to chars/4.
const SPECIAL: [&str; 2] = ["<|endoftext|>", "<|endofprompt|>"];

/// Runs of non-whitespace longer than this are encoded in pieces: BPE within
/// one pre-token is worse than linear (Node: 20,000 copies of one letter took
/// ~19 s).
const MAX_RUN: usize = 256;

const TRUNCATION_MARKER: &str = "\n…[truncated]";

/// The text contains a special token; js-tiktoken throws here.
struct SpecialToken;

/// `\s` in a JavaScript regex without the `u` flag, per UTF-16 unit (every
/// JavaScript whitespace character is in the BMP).
const fn js_space_unit(u: u16) -> bool {
    matches!(
        u,
        0x09..=0x0d
            | 0x20
            | 0xa0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

fn encode_piece(enc: &CoreBPE, units: &[u16], ids: &mut Vec<u32>) -> Result<(), SpecialToken> {
    if units.is_empty() {
        return Ok(());
    }
    let text = String::from_utf16_lossy(units);
    if SPECIAL.iter().any(|s| text.contains(s)) {
        return Err(SpecialToken);
    }
    ids.extend(enc.encode_ordinary(&text));
    Ok(())
}

/// Node's `encodeIds`: the whole text, or, when it holds a run of more than
/// `MAX_RUN` non-whitespace units, the text between runs plus each run in
/// `MAX_RUN`-unit pieces.
fn encode_ids(enc: &CoreBPE, text: &str) -> Result<Vec<u32>, SpecialToken> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut ids = Vec::new();
    let mut last = 0;
    let mut i = 0;
    while i < units.len() {
        if js_space_unit(units[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < units.len() && !js_space_unit(units[i]) {
            i += 1;
        }
        if i - start > MAX_RUN {
            encode_piece(enc, &units[last..start], &mut ids)?;
            for piece in units[start..i].chunks(MAX_RUN) {
                encode_piece(enc, piece, &mut ids)?;
            }
            last = i;
        }
    }
    encode_piece(enc, &units[last..], &mut ids)?;
    Ok(ids)
}

fn chars_div_4(text: &str) -> usize {
    crate::js::utf16_len(text).div_ceil(4)
}

/// Node's `estimateTokens`: `o200k_base` token count, chars/4 (UTF-16 units)
/// when the encoder is unavailable or the text holds a special token.
// ponytail: no memo cache (Node keeps an LRU by content string because
// js-tiktoken is slow); the count is identical, add one if profiling of
// compaction shows repeated large strings dominating.
#[must_use]
pub fn estimate_tokens(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }
    match ENCODER.as_ref().map(|enc| encode_ids(enc, content)) {
        Some(Ok(ids)) => ids.len(),
        _ => chars_div_4(content),
    }
}

/// JavaScript's `trimEnd()`.
fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(|c: char| u16::try_from(u32::from(c)).is_ok_and(js_space_unit))
}

/// Node's `truncateToTokens`: `text` cut on token boundaries so the result,
/// including the truncation marker, is at most `budget` tokens.
///
/// Deviation (known issue 16): Node throws when `text` holds a special token;
/// Rust takes the chars/4 path Node uses when the encoder is unavailable.
#[must_use]
pub fn truncate_to_tokens(text: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let encoded = ENCODER
        .as_ref()
        .and_then(|enc| encode_ids(enc, text).ok().map(|ids| (enc, ids)));
    let Some((enc, ids)) = encoded else {
        if chars_div_4(text) <= budget {
            return text.to_owned();
        }
        let keep = crate::js::utf16_to_byte(text, budget.saturating_sub(4) * 4);
        return format!("{}{TRUNCATION_MARKER}", js_trim_end(&text[..keep]));
    };
    if ids.len() <= budget {
        return text.to_owned();
    }
    let keep = budget.saturating_sub(enc.encode_ordinary(TRUNCATION_MARKER).len());
    // TextDecoder and from_utf8_lossy both replace each maximal invalid
    // subpart with one U+FFFD. Every id came from this vocabulary, so decoding
    // cannot fail; an empty prefix is the safe answer if it ever did.
    let bytes = enc.decode_bytes(&ids[..keep]).unwrap_or_default();
    format!(
        "{}{TRUNCATION_MARKER}",
        js_trim_end(&String::from_utf8_lossy(&bytes))
    )
}

/// Node's `truncateLinesToTokens`: whole lines (best first) until the running
/// total, one token per joining newline, would exceed `budget`. The first line
/// is always kept. Returns the kept lines and whether any were dropped.
#[must_use]
pub fn truncate_lines_to_tokens<S: AsRef<str>>(lines: &[S], budget: usize) -> (Vec<&str>, bool) {
    let mut kept = Vec::new();
    let mut used = 0;
    for line in lines {
        let cost = estimate_tokens(line.as_ref()) + usize::from(!kept.is_empty());
        if used + cost > budget && !kept.is_empty() {
            return (kept, true);
        }
        used += cost;
        kept.push(line.as_ref());
    }
    (kept, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_simple_counts() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hello world"), 2);
    }

    #[test]
    fn special_token_falls_back_to_quarter_length() {
        let s = "say <|endoftext|> now";
        assert_eq!(estimate_tokens(s), s.len().div_ceil(4));
    }

    #[test]
    fn truncation_stays_within_budget() {
        let text = "word ".repeat(500);
        let out = truncate_to_tokens(&text, 20);
        assert!(out.ends_with(TRUNCATION_MARKER));
        assert!(estimate_tokens(&out) <= 20);
        assert_eq!(truncate_to_tokens("short", 20), "short");
        assert_eq!(truncate_to_tokens("short", 0), "");
    }

    #[test]
    fn first_line_always_kept() {
        let long = "x ".repeat(100);
        let lines = [long.as_str(), "b"];
        let (kept, truncated) = truncate_lines_to_tokens(&lines, 3);
        assert_eq!((kept.len(), truncated), (1, true));
    }
}
