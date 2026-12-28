//! Live artifacts for the Rust backend (src/core/artifacts): the template
//! renderer and author-time script extraction, the embed CSP, slug rules and
//! conflicts, version writes and restores, signed share links, and the
//! `artifact_token` viewer check with its process-local revocation cutoffs.
//!
//! The hosted page documents and stylesheets are in [`page`]; the JS bundler
//! in [`bundler`]; the toolbox (collectors, transforms, widgets, exports) in
//! [`toolbox`]; the data bus, widget rendering and exports of a page in
//! [`pipeline`]. Not here yet: cleanup tasks and gateway events. The artifact
//! token itself lives in `octipus_security::artifact_token`. The dark
//! `artifacts` REST group (`octipus-api` `routes/artifacts.rs`) uses it.

pub mod bundler;
pub mod csp;
#[cfg(test)]
mod hostile;
pub mod page;
pub mod pipeline;
pub mod render;
pub mod repository;
pub mod share_link;
pub mod slug;
pub mod source;
pub mod toolbox;
pub mod version_writer;
pub mod viewer_access;

/// A failed artifact operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Security(#[from] octipus_security::SecurityError),
    /// `assertNoCredentialTemplates` refused a write (`{{secret:…}}` / `${vault.…}`).
    #[error("{0}")]
    CredentialTemplate(&'static str),
    /// `hexToBase64` in csp.ts: a script hash that is not 64 hex characters.
    #[error("csp: invalid sha256 hex (expect 64 hex chars)")]
    InvalidScriptHash,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// JavaScript `String(value)` threw: an object with an own `toString`
    /// key (never callable in JSON) has no primitive value.
    #[error("Cannot convert object to primitive value")]
    NoPrimitive,
    /// `new Date(Date.now() + ttl * 1000)` is an Invalid Date (NaN TTL).
    #[error("invalid share-link ttl")]
    InvalidTtl,
}

pub type Result<T> = std::result::Result<T, Error>;

/// A JavaScript `RegExp` without the `u` flag. With `ignore_case`, `/i` is
/// spelled out as ASCII case classes: without `u`, JavaScript folds only
/// within ASCII here (`/script/i` does not match `ſcript`, U+017F), while
/// regress folds `ſ` to `s`. Covers literal letters and `a-z` ranges, the
/// only letters these patterns hold.
#[allow(clippy::expect_used)] // fixed patterns, compiled by every test
pub(crate) fn js_regex(pattern: &str, ignore_case: bool) -> regress::Regex {
    let pattern = if ignore_case {
        ascii_ci(pattern)
    } else {
        pattern.to_owned()
    };
    regress::Regex::new(&pattern).expect("fixed pattern")
}

/// [`js_regex`] that never backtracks, for text from outside: a page of
/// unclosed tags kept some of these patterns busy for minutes. Without
/// backreferences and lookarounds.
#[allow(clippy::expect_used)] // fixed patterns, compiled by every test
pub(crate) fn linear_regex(pattern: &str, ignore_case: bool) -> regex::Regex {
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

fn ascii_ci(pattern: &str) -> String {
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

/// Milliseconds since the epoch (`Date.now()`).
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ascii_case_classes() {
        assert_eq!(
            super::ascii_ci(r"<script\b[^a-z\s]on"),
            r"<[sS][cC][rR][iI][pP][tT]\b[^a-zA-Z\s][oO][nN]"
        );
        let re = super::js_regex(r"\bsrc\s*=", true);
        assert!(re.find("SRC =").is_some());
        assert!(re.find("\u{17f}rc=").is_none());
    }
}
