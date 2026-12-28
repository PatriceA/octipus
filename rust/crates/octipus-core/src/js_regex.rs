//! JavaScript regular expressions for text from outside. An engine that goes back
//! and tries again was kept busy for minutes by some short texts, such as a line
//! of `#` or a page of unclosed tags; the `regex` crate reads each text once.

/// `pattern` as JavaScript reads it without the `u` flag, but never backtracking.
/// Without backreferences and lookarounds. Write out what `.` means.
///
/// # Panics
/// The pattern is wrong: these are fixed, and each is compiled by a test.
#[must_use]
#[allow(clippy::expect_used)] // fixed patterns, compiled by every test
pub fn linear(pattern: &str, ignore_case: bool) -> regex::Regex {
    let pattern = if ignore_case {
        ascii_ci(pattern)
    } else {
        pattern.to_owned()
    };
    // JavaScript's `\s`, `\S`, `\b` and `\w`.
    let pattern = pattern
        .replace(r"[\s\S]", "(?s:.)")
        .replace(r"\S", r"[^\s\x{feff}--\x{85}]")
        .replace(r"\s", r"[\s\x{feff}--\x{85}]")
        .replace(r"\b", r"(?-u:\b)")
        .replace(r"\w", "[0-9A-Za-z_]");
    regex::Regex::new(&pattern).expect("fixed pattern")
}

/// Literal letters and `a-z` ranges in both cases: without `u`, `/i` folds only
/// within ASCII.
#[must_use]
pub fn ascii_ci(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() * 2);
    let (mut escaped, mut in_class) = (false, false);
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if escaped {
            out.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' => {
                escaped = true;
                out.push(c);
            }
            '[' if !in_class => {
                in_class = true;
                out.push(c);
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            c if c.is_ascii_alphabetic() && in_class => {
                // `a-z` becomes `a-zA-Z`; a lone letter gets its other case.
                if chars.peek() == Some(&'-') {
                    let mut ahead = chars.clone();
                    ahead.next();
                    if let Some(end) = ahead.next().filter(char::is_ascii_alphabetic) {
                        chars = ahead;
                        let (lo, hi) = (c.to_ascii_lowercase(), end.to_ascii_lowercase());
                        let (ulo, uhi) = (lo.to_ascii_uppercase(), hi.to_ascii_uppercase());
                        out.extend([lo, '-', hi, ulo, '-', uhi]);
                        continue;
                    }
                }
                out.extend([c.to_ascii_lowercase(), c.to_ascii_uppercase()]);
            }
            c if c.is_ascii_alphabetic() => {
                out.extend(['[', c.to_ascii_lowercase(), c.to_ascii_uppercase(), ']']);
            }
            c => out.push(c),
        }
    }
    out
}
