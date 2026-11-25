//! Opaque bearer values: session tokens and their cookie
//! (`src/api/session-cookie.ts`, `SessionManager`) and personal API tokens
//! (`src/security/api-tokens.ts`).

use crate::Result;
use crate::crypto::{base64url, generate_token, random_bytes, sha256_hex};

/// `SessionManager.create`: 32 random bytes as hex.
///
/// # Errors
/// [`crate::SecurityError::Random`] when the OS random source fails.
pub fn generate_session_token() -> Result<String> {
    generate_token::<32>()
}

/// kv key of a session: `session:` + sha256 hex of the token.
#[must_use]
pub fn session_cache_key(token: &str) -> String {
    format!("session:{}", sha256_hex(token.as_bytes()))
}

/// kv key listing a user's sessions.
#[must_use]
pub fn user_sessions_key(user_id: &str) -> String {
    format!("user-sessions:{user_id}")
}

/// `requestIsHttps`: the first `X-Forwarded-Proto` value when that header is
/// set and non-empty, otherwise whether the request URL itself is https.
#[must_use]
pub fn request_is_https(forwarded_proto: Option<&str>, url_is_https: bool) -> bool {
    match forwarded_proto.filter(|v| !v.is_empty()) {
        Some(v) => v
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("https"),
        None => url_is_https,
    }
}

/// `sessionCookie`: `Secure` only over https, `Max-Age` only when given.
#[must_use]
pub fn session_cookie(token: &str, https: bool, max_age: Option<i64>) -> String {
    let secure = if https { "; Secure" } else { "" };
    let max_age = max_age
        .map(|age| format!("; Max-Age={age}"))
        .unwrap_or_default();
    format!("session_token={token}; HttpOnly; SameSite=Strict; Path=/{secure}{max_age}")
}

/// `clearSessionCookie`.
#[must_use]
pub fn clear_session_cookie(https: bool) -> String {
    session_cookie("", https, Some(0))
}

const API_TOKEN_PREFIX: &str = "octi_";

/// `generateTokenPlaintext`: `octi_` + unpadded base64url of 32 random bytes.
///
/// # Errors
/// [`crate::SecurityError::Random`] when the OS random source fails.
pub fn generate_api_token() -> Result<String> {
    Ok(format!(
        "{API_TOKEN_PREFIX}{}",
        base64url(&random_bytes::<32>()?)
    ))
}

/// `hashToken`: the stored form of an API token.
#[must_use]
pub fn hash_api_token(plaintext: &str) -> String {
    sha256_hex(plaintext.as_bytes())
}

/// `looksLikeApiToken`: prefix plus at least 32 base64url characters.
#[must_use]
pub fn looks_like_api_token(value: &str) -> bool {
    value.strip_prefix(API_TOKEN_PREFIX).is_some_and(|tail| {
        tail.len() >= 32
            && tail
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_proto_wins_unless_empty() {
        assert!(request_is_https(Some(" HTTPS , http"), false));
        assert!(!request_is_https(Some("http"), true));
        assert!(request_is_https(Some(""), true));
        assert!(!request_is_https(None, false));
    }

    #[test]
    fn api_token_shape() {
        let t = generate_api_token().expect("token");
        assert_eq!(t.len(), 48);
        assert!(looks_like_api_token(&t));
        assert!(!looks_like_api_token("octi_short"));
        assert!(!looks_like_api_token(&format!("octi_{}", "a=".repeat(20))));
    }
}
