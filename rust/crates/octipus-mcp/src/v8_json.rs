//! `JSON.parse` error wording of V8 (Node 26), so parse failures surface with
//! the same text as the Node MCP server.
//!
//! The scanner mirrors V8's `JsonParser`: positions are UTF-16 code units, and
//! each malformed input reports the same message and position V8 does. It only
//! validates; values are still parsed with `serde_json`.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Inputs V8 reports as `"<source>" is not valid JSON` without a token.
const SPECIAL: [&str; 4] = ["[object Object]", "undefined", "Infinity", "NaN"];
/// Context characters V8 quotes on each side of the unexpected token.
const CONTEXT: usize = 10;

enum Frame {
    Array,
    Object,
}

struct Scanner<'a> {
    src: &'a [u16],
    pos: usize,
}

type Scan = Result<(), String>;

impl Scanner<'_> {
    fn peek(&self) -> Option<u16> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(0x20 | 0x09 | 0x0a | 0x0d)) {
            self.pos += 1;
        }
    }

    fn is(&self, c: u8) -> bool {
        self.peek() == Some(u16::from(c))
    }

    fn digit(&self) -> bool {
        matches!(self.peek(), Some(c) if (0x30..=0x39).contains(&c))
    }

    fn digits(&mut self) {
        while self.digit() {
            self.pos += 1;
        }
    }

    /// Message with `at position N (line L column C)` appended, as V8 formats it.
    fn at(&self, what: &str) -> String {
        let (mut line, mut start, mut i) = (1, 0, 0);
        while i < self.pos {
            let c = self.src[i];
            if c == 0x0d && self.src.get(i + 1) == Some(&0x0a) {
                i += 1;
            }
            if c == 0x0a || c == 0x0d {
                line += 1;
                start = i + 1;
            }
            i += 1;
        }
        format!(
            "{what} at position {} (line {line} column {})",
            self.pos,
            self.pos - start + 1
        )
    }

    /// V8's message for an unexpected character at the cursor (or end of input).
    fn unexpected(&self) -> String {
        let Some(c) = self.peek() else {
            return "Unexpected end of JSON input".into();
        };
        if c == u16::from(b'"') {
            return self.at("Unexpected string in JSON");
        }
        if c == u16::from(b'-') || (0x30..=0x39).contains(&c) {
            return self.at("Unexpected number in JSON");
        }
        let text = utf16;
        let whole = text(self.src);
        if SPECIAL.contains(&whole.as_str()) {
            return format!("\"{whole}\" is not valid JSON");
        }
        let (len, pos) = (self.src.len(), self.pos);
        let quoted = if len <= 2 * CONTEXT {
            format!("\"{whole}\"")
        } else if pos < CONTEXT {
            format!("\"{}\"...", text(&self.src[..pos + CONTEXT]))
        } else if pos < len - CONTEXT {
            format!(
                "...\"{}\"...",
                text(&self.src[pos - CONTEXT..pos + CONTEXT])
            )
        } else {
            format!("...\"{}\"", text(&self.src[pos - CONTEXT..]))
        };
        format!(
            "Unexpected token '{}', {quoted} is not valid JSON",
            text(&[c])
        )
    }

    /// Scans a string; the cursor is on the opening quote.
    fn string(&mut self) -> Scan {
        self.pos += 1;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.at("Unterminated string in JSON"));
            };
            match c {
                0x22 => {
                    self.pos += 1;
                    return Ok(());
                }
                0x5c => {
                    self.pos += 1;
                    match self.peek() {
                        None => return Err(self.unexpected()),
                        Some(0x75) => {
                            self.pos += 1;
                            for _ in 0..4 {
                                if !matches!(self.peek(), Some(h) if char::from_u32(h.into()).is_some_and(|h| h.is_ascii_hexdigit()))
                                {
                                    return Err(self.at("Bad Unicode escape in JSON"));
                                }
                                self.pos += 1;
                            }
                        }
                        Some(e) if b"\"\\/bfnrt".iter().any(|&v| u16::from(v) == e) => {
                            self.pos += 1;
                        }
                        Some(_) => return Err(self.at("Bad escaped character in JSON")),
                    }
                }
                c if c < 0x20 => {
                    return Err(self.at("Bad control character in string literal in JSON"));
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Scans a number; the cursor is on `-` or a digit.
    fn number(&mut self) -> Scan {
        if self.is(b'-') {
            self.pos += 1;
            if !self.digit() {
                return Err(self.at("No number after minus sign in JSON"));
            }
        }
        if self.is(b'0') {
            self.pos += 1;
            if self.digit() {
                return Err(self.at("Unexpected number in JSON"));
            }
        } else {
            self.digits();
        }
        if self.is(b'.') {
            self.pos += 1;
            if !self.digit() {
                return Err(self.at("Unterminated fractional number in JSON"));
            }
            self.digits();
        }
        if self.is(b'e') || self.is(b'E') {
            self.pos += 1;
            if self.is(b'+') || self.is(b'-') {
                self.pos += 1;
            }
            if !self.digit() {
                return Err(self.at("Exponent part is missing a number in JSON"));
            }
            self.digits();
        }
        Ok(())
    }

    /// Scans `true`/`false`/`null`; the cursor is on the first letter.
    fn literal(&mut self, word: &[u8]) -> Scan {
        for &w in &word[1..] {
            self.pos += 1;
            if !self.is(w) {
                return Err(self.unexpected());
            }
        }
        self.pos += 1;
        Ok(())
    }

    /// Scans an object key and its colon; the cursor is on the key's quote.
    fn key(&mut self) -> Scan {
        self.string()?;
        self.skip_ws();
        if !self.is(b':') {
            return Err(self.at("Expected ':' after property name in JSON"));
        }
        self.pos += 1;
        Ok(())
    }

    /// Validates the whole input. Iterative, so deep nesting cannot overflow.
    fn run(&mut self) -> Scan {
        let mut stack = Vec::new();
        'value: loop {
            self.skip_ws();
            match self.peek().and_then(|c| u8::try_from(c).ok()) {
                Some(b'"') => self.string()?,
                Some(b'-' | b'0'..=b'9') => self.number()?,
                Some(b't') => self.literal(b"true")?,
                Some(b'f') => self.literal(b"false")?,
                Some(b'n') => self.literal(b"null")?,
                Some(b'[') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.is(b']') {
                        self.pos += 1;
                    } else {
                        stack.push(Frame::Array);
                        continue 'value;
                    }
                }
                Some(b'{') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.is(b'}') {
                        self.pos += 1;
                    } else if self.is(b'"') {
                        self.key()?;
                        stack.push(Frame::Object);
                        continue 'value;
                    } else {
                        return Err(self.at("Expected property name or '}' in JSON"));
                    }
                }
                _ => return Err(self.unexpected()),
            }
            // A value is complete: close containers or move to the next element.
            loop {
                self.skip_ws();
                match stack.last() {
                    None if self.peek().is_none() => return Ok(()),
                    None => return Err(self.at("Unexpected non-whitespace character after JSON")),
                    Some(Frame::Array) if self.is(b',') => {
                        self.pos += 1;
                        continue 'value;
                    }
                    Some(Frame::Array) if self.is(b']') => {}
                    Some(Frame::Array) => {
                        return Err(self.at("Expected ',' or ']' after array element in JSON"));
                    }
                    Some(Frame::Object) if self.is(b',') => {
                        self.pos += 1;
                        self.skip_ws();
                        if !self.is(b'"') {
                            return Err(self.at("Expected double-quoted property name in JSON"));
                        }
                        self.key()?;
                        continue 'value;
                    }
                    Some(Frame::Object) if self.is(b'}') => {}
                    Some(Frame::Object) => {
                        return Err(self.at("Expected ',' or '}' after property value in JSON"));
                    }
                }
                self.pos += 1;
                stack.pop();
            }
        }
    }
}

/// Rust strings cannot hold the lone UTF-16 surrogates V8 diagnostics can
/// quote (an astral character cut at the context edge or as the token). Each
/// one is carried as `MARK`, a per-process random 64-bit nonce and the unit in
/// four hex digits, and becomes a `\udXXX` escape again in the serialized
/// JSON-RPC text, as `JSON.stringify` writes it. Every real character,
/// including private-use and noncharacter code points, passes through as is.
// ponytail: text that reproduces MARK plus the nonce (2^-64 guess) would be
// rewritten too; carry diagnostics out of band if that ever matters.
const MARK: char = '\u{FDD0}';

/// `MARK` followed by this process's nonce in 16 hex digits.
fn carrier() -> &'static str {
    use std::hash::BuildHasher as _;
    static CARRIER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CARRIER.get_or_init(|| {
        let nonce = std::collections::hash_map::RandomState::new().hash_one(0_u8);
        format!("{MARK}{nonce:016x}")
    })
}

/// Decodes UTF-16, replacing each lone surrogate with a carrier token.
pub(crate) fn utf16(src: &[u16]) -> String {
    let mut out = String::with_capacity(src.len());
    for r in char::decode_utf16(src.iter().copied()) {
        match r {
            Ok(c) => out.push(c),
            Err(e) => {
                let _ = write!(out, "{}{:04x}", carrier(), e.unpaired_surrogate());
            }
        }
    }
    out
}

/// Turns carrier tokens in serialized JSON back into `\udXXX` escapes. They
/// only occur inside JSON strings, where the escape is valid.
pub(crate) fn escape_lone_surrogates(json: &str) -> Cow<'_, str> {
    let carrier = carrier();
    if !json.contains(carrier) {
        return Cow::Borrowed(json);
    }
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(at) = rest.find(carrier) {
        out.push_str(&rest[..at]);
        out.push_str("\\u");
        rest = &rest[at + carrier.len()..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The message V8's `JSON.parse(text)` throws, or `None` if `text` is valid JSON.
pub(crate) fn parse_error(text: &str) -> Option<String> {
    let src: Vec<u16> = text.encode_utf16().collect();
    Scanner { src: &src, pos: 0 }.run().err()
}

#[cfg(test)]
mod tests {
    use super::{escape_lone_surrogates, parse_error};

    /// Lone surrogates V8 quotes survive as `JSON.stringify` escapes; texts
    /// captured from Node v26.13.0 `JSON.stringify(err.message)`.
    #[test]
    fn lone_surrogates_serialize_as_json_stringify_escapes() {
        let cases = [
            (
                "\u{1F600}".to_owned(),
                r#""Unexpected token '\ud83d', \"😀\" is not valid JSON""#,
            ),
            (
                format!("{}\u{1F600}{}", "A".repeat(9), "A".repeat(12)),
                r#""Unexpected token 'A', \"AAAAAAAAA\ud83d\"... is not valid JSON""#,
            ),
        ];
        let private_use = [
            (
                "\u{10F800}".to_owned(),
                "\"Unexpected token '\\udbfe', \\\"\u{10F800}\\\" is not valid JSON\"",
            ),
            (
                format!("{}\u{10F800}{}", "A".repeat(9), "A".repeat(12)),
                r#""Unexpected token 'A', \"AAAAAAAAA\udbfe\"... is not valid JSON""#,
            ),
            (
                "\u{FDD0}x".to_owned(),
                "\"Unexpected token '\u{FDD0}', \\\"\u{FDD0}x\\\" is not valid JSON\"",
            ),
        ];
        for (input, expected) in cases.into_iter().chain(private_use) {
            let message = parse_error(&input).unwrap_or_default();
            let json = serde_json::to_string(&message).unwrap_or_default();
            assert_eq!(escape_lone_surrogates(&json), expected, "input {input:?}");
        }
        // Real characters, including the old U+10F800.. carrier range and MARK
        // itself, are never rewritten.
        for real in [
            r#""😀 ok""#,
            "\"\u{10F800}\u{10FFFF}\u{FDD0}\"",
            "\"\u{FDD0}0123\"",
        ] {
            assert_eq!(escape_lone_surrogates(real), real);
        }
    }

    #[test]
    fn surrogate_escape_writer_preserves_marker_shaped_user_text() {
        // Exercise several carrier-like values beside a genuine diagnostic
        // surrogate; real text must survive both one and repeated rewrites.
        let diagnostic = parse_error("😀").expect("invalid JSON");
        for suffix in ["", "d800", "0123456789abcdefd800", "ffffffffffffffffdfff"] {
            let real = format!("\u{FDD0}{suffix}\u{FDD1}\u{FFFE}\u{FFFF}\u{10FFFE}");
            let json = serde_json::to_string(&(real.clone(), &diagnostic)).expect("serialize");
            let escaped = escape_lone_surrogates(&json);
            assert!(escaped.contains(&real));
            assert!(escaped.contains(r"\ud83d"));
            assert_eq!(escape_lone_surrogates(&escaped), escaped);
        }
    }

    /// Expected texts captured from Node v26.13.0 `JSON.parse`.
    const CASES: &[(&str, &str)] = &[
        (
            "not-json",
            "Unexpected token 'o', \"not-json\" is not valid JSON",
        ),
        ("", "Unexpected end of JSON input"),
        ("   ", "Unexpected end of JSON input"),
        (
            "{",
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)",
        ),
        ("[1,", "Unexpected end of JSON input"),
        (
            "[1",
            "Expected ',' or ']' after array element in JSON at position 2 (line 1 column 3)",
        ),
        ("[", "Unexpected end of JSON input"),
        (
            "{\"a\":1",
            "Expected ',' or '}' after property value in JSON at position 6 (line 1 column 7)",
        ),
        (
            "{\"a\" 1}",
            "Expected ':' after property name in JSON at position 5 (line 1 column 6)",
        ),
        (
            "{\"a\"",
            "Expected ':' after property name in JSON at position 4 (line 1 column 5)",
        ),
        (
            "{a:1}",
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)",
        ),
        (
            "[1 2]",
            "Expected ',' or ']' after array element in JSON at position 3 (line 1 column 4)",
        ),
        (
            "\"abc",
            "Unterminated string in JSON at position 4 (line 1 column 5)",
        ),
        (
            "\"a\u{1}\"",
            "Bad control character in string literal in JSON at position 2 (line 1 column 3)",
        ),
        (
            "\"\\q\"",
            "Bad escaped character in JSON at position 2 (line 1 column 3)",
        ),
        (
            "{\"a\\q\":1}",
            "Bad escaped character in JSON at position 4 (line 1 column 5)",
        ),
        (
            "\"\\u12g4\"",
            "Bad Unicode escape in JSON at position 5 (line 1 column 6)",
        ),
        (
            "\"\\u12",
            "Bad Unicode escape in JSON at position 5 (line 1 column 6)",
        ),
        ("\"\\", "Unexpected end of JSON input"),
        (
            "1.",
            "Unterminated fractional number in JSON at position 2 (line 1 column 3)",
        ),
        (
            "1.e",
            "Unterminated fractional number in JSON at position 2 (line 1 column 3)",
        ),
        (
            "-",
            "No number after minus sign in JSON at position 1 (line 1 column 2)",
        ),
        (
            "[-]",
            "No number after minus sign in JSON at position 2 (line 1 column 3)",
        ),
        (
            "1e",
            "Exponent part is missing a number in JSON at position 2 (line 1 column 3)",
        ),
        (
            "1e+",
            "Exponent part is missing a number in JSON at position 3 (line 1 column 4)",
        ),
        (
            "01",
            "Unexpected number in JSON at position 1 (line 1 column 2)",
        ),
        (
            "-01",
            "Unexpected number in JSON at position 2 (line 1 column 3)",
        ),
        (
            "t1",
            "Unexpected number in JSON at position 1 (line 1 column 2)",
        ),
        (
            "t\"",
            "Unexpected string in JSON at position 1 (line 1 column 2)",
        ),
        ("tru", "Unexpected end of JSON input"),
        ("nulx", "Unexpected token 'x', \"nulx\" is not valid JSON"),
        (
            "{\"a\":tru}",
            "Unexpected token '}', \"{\"a\":tru}\" is not valid JSON",
        ),
        (
            "[1]x",
            "Unexpected non-whitespace character after JSON at position 3 (line 1 column 4)",
        ),
        (
            "[1]\u{a0}",
            "Unexpected non-whitespace character after JSON at position 3 (line 1 column 4)",
        ),
        (
            "\"\u{1F600}\" x",
            "Unexpected non-whitespace character after JSON at position 5 (line 1 column 6)",
        ),
        ("undefined", "\"undefined\" is not valid JSON"),
        ("NaN", "\"NaN\" is not valid JSON"),
        ("[object Object]", "\"[object Object]\" is not valid JSON"),
        (
            "{\"a\":1,}",
            "Expected double-quoted property name in JSON at position 7 (line 1 column 8)",
        ),
        (
            "{\"a\":1,",
            "Expected double-quoted property name in JSON at position 7 (line 1 column 8)",
        ),
        ("[1,]", "Unexpected token ']', \"[1,]\" is not valid JSON"),
        (
            "ABCDEFGHIJKLMNOPQRST",
            "Unexpected token 'A', \"ABCDEFGHIJKLMNOPQRST\" is not valid JSON",
        ),
        (
            "ABCDEFGHIJKLMNOPQRSTU",
            "Unexpected token 'A', \"ABCDEFGHIJ\"... is not valid JSON",
        ),
        (
            "this is a rather long html body <html>",
            "Unexpected token 'h', \"this is a r\"... is not valid JSON",
        ),
        (
            "[1,2,3,4,5,6,7,8,9,10,11,]",
            "Unexpected token ']', ...\"8,9,10,11,]\" is not valid JSON",
        ),
        (
            "[1,1,1,1,1,1,,1,1,1,1,1,1,1,1]",
            "Unexpected token ',', ...\"1,1,1,1,1,,1,1,1,1,1\"... is not valid JSON",
        ),
        (
            "[\r\n1 2]",
            "Expected ',' or ']' after array element in JSON at position 5 (line 2 column 3)",
        ),
        (
            "[\r1 2]",
            "Expected ',' or ']' after array element in JSON at position 4 (line 2 column 3)",
        ),
        (
            "[\n\r1 2]",
            "Expected ',' or ']' after array element in JSON at position 5 (line 3 column 3)",
        ),
        (
            "1\n\n x",
            "Unexpected non-whitespace character after JSON at position 4 (line 3 column 2)",
        ),
        (
            "\u{a0}[1]",
            "Unexpected token '\u{a0}', \"\u{a0}[1]\" is not valid JSON",
        ),
    ];

    #[test]
    fn accepts_valid_unicode_numbers_and_deep_nesting_without_a_diagnostic() {
        for input in [
            r#"{"token":"😀","escaped":"\ud83d\ude00"}"#,
            "[-0,0.0,1e+2,-1E-2,true,false,null]",
            r#"{"a":[{},[],{"b":[]}]}"#,
            // The scanner must not invent a V8 error when only serde_json's
            // numeric range rejects the input; auth retains its fallback.
            "1e400",
        ] {
            assert_eq!(parse_error(input), None, "input {input:?}");
        }
        let deeply_nested = format!("{}0{}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(parse_error(&deeply_nested), None);
    }

    #[test]
    fn matches_node_json_parse_messages() {
        for &(input, expected) in CASES {
            assert_eq!(
                parse_error(input).as_deref(),
                Some(expected),
                "input {input:?}"
            );
        }
        for valid in [
            "{}",
            " [1, -0.5e+3, \"\\u00aF\\n\", true, false, null] ",
            "{\"a\":{\"b\":[]}}",
        ] {
            assert_eq!(parse_error(valid), None, "input {valid:?}");
        }
        assert_eq!(
            parse_error(&"[".repeat(100_000)),
            Some("Unexpected end of JSON input".into())
        );
    }
}
