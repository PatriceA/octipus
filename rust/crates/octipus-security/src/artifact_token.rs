//! The HS256 artifact token of `src/core/artifacts/token.ts`, the only
//! JWT-shaped token the backend signs. Header `{"alg":"HS256","typ":"AT"}`,
//! compact unpadded base64url. Sessions are opaque tokens, not JWTs.

use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::crypto::{base64url, hkdf_sha256, node_base64_decode};
use crate::{Result, SecurityError};

/// `b64url(JSON.stringify({ alg: 'HS256', typ: 'AT' }))`.
const HEADER_B64: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkFUIn0";

/// HMAC key of the artifact token. `Debug` is redacted.
#[derive(Clone)]
pub struct ArtifactTokenKey(Vec<u8>);

impl std::fmt::Debug for ArtifactTokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ArtifactTokenKey(<redacted>)")
    }
}

impl ArtifactTokenKey {
    /// `getSigningKey`: settings `artifacts.tokenSecret` (UTF-8 bytes) when it
    /// has at least 16 UTF-16 code units, else
    /// HKDF-SHA256(ikm = `JWT_SECRET`, salt = `octipus-artifact-token-v1`,
    /// info = `artifact`).
    ///
    /// # Errors
    /// [`SecurityError::MissingSecret`] when neither is usable.
    pub fn resolve(token_secret: Option<&str>, jwt_secret: Option<&str>) -> Result<Self> {
        if let Some(secret) = token_secret.filter(|s| s.encode_utf16().count() >= 16) {
            return Ok(Self(secret.as_bytes().to_vec()));
        }
        match jwt_secret.filter(|s| !s.is_empty()) {
            Some(base) => Ok(Self(
                hkdf_sha256(base.as_bytes(), b"octipus-artifact-token-v1", b"artifact")
                    .0
                    .to_vec(),
            )),
            None => Err(SecurityError::MissingSecret(
                "artifacts.tokenSecret or JWT_SECRET must be configured",
            )),
        }
    }

    fn mac(&self, signed: &str) -> Result<Hmac<Sha256>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0)
            .map_err(|_| SecurityError::Invalid("hmac key"))?;
        mac.update(signed.as_bytes());
        Ok(mac)
    }
}

/// Claims to sign. Field order is the serialisation order of Node's
/// `{ ...payload, aud }` as the one caller builds it, so tokens are identical.
#[derive(Debug, Clone, Serialize)]
pub struct ArtifactClaims {
    pub aid: String,
    pub wid: String,
    pub iat: i64,
    pub exp: i64,
    pub slid: Option<String>,
}

#[derive(Serialize)]
struct Wire<'a> {
    aid: &'a str,
    wid: &'a str,
    scope: &'static str,
    iat: i64,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    slid: Option<&'a str>,
    aud: String,
}

/// `signArtifactToken`. Scope is always `view`.
///
/// # Errors
/// Only if the claims cannot be serialised or the MAC cannot be keyed,
/// neither of which happens for valid input.
pub fn sign(claims: &ArtifactClaims, key: &ArtifactTokenKey) -> Result<String> {
    let wire = Wire {
        aid: &claims.aid,
        wid: &claims.wid,
        scope: "view",
        iat: claims.iat,
        exp: claims.exp,
        slid: claims.slid.as_deref(),
        aud: format!("artifact:{}", claims.aid),
    };
    let body = serde_json::to_vec(&wire).map_err(|_| SecurityError::Invalid("claims"))?;
    let signed = format!("{HEADER_B64}.{}", base64url(&body));
    let sig = key.mac(&signed)?.finalize().into_bytes();
    Ok(format!("{signed}.{}", base64url(&sig)))
}

/// `verifyArtifactToken` at time `now` (seconds). Returns the payload object
/// as Node does (unknown fields kept, `wid` not checked), or `None`.
#[must_use]
pub fn verify(
    token: &str,
    key: &ArtifactTokenKey,
    expected_aid: &str,
    now: i64,
) -> Option<Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    let [h, p, s] = parts.as_slice() else {
        return None;
    };
    key.mac(&format!("{h}.{p}"))
        .ok()?
        .verify_slice(&node_base64_decode(s))
        .ok()?;
    let Value::Object(payload) = serde_json::from_slice(&node_base64_decode(p)).ok()? else {
        return None;
    };
    let str_eq = |k: &str, v: &str| payload.get(k).and_then(Value::as_str) == Some(v);
    if !str_eq("aud", &format!("artifact:{expected_aid}"))
        || !str_eq("scope", "view")
        || !str_eq("aid", expected_aid)
    {
        return None;
    }
    if !payload.get("iat").is_some_and(Value::is_number) {
        return None;
    }
    let exp = payload.get("exp").and_then(Value::as_f64)?;
    // `now` is a Unix time in seconds; far inside f64's exact integer range.
    #[allow(clippy::cast_precision_loss)]
    let expired = exp < now as f64;
    if expired { None } else { Some(payload) }
}

/// [`verify`] at the current system time.
#[must_use]
pub fn verify_now(
    token: &str,
    key: &ArtifactTokenKey,
    expected_aid: &str,
) -> Option<Map<String, Value>> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    verify(token, key, expected_aid, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_constant_matches_node() {
        assert_eq!(HEADER_B64, base64url(br#"{"alg":"HS256","typ":"AT"}"#));
    }

    #[test]
    fn short_settings_secret_falls_back_to_jwt_secret() {
        let hkdf = ArtifactTokenKey::resolve(None, Some("j")).expect("key");
        let short = ArtifactTokenKey::resolve(Some("fifteen-chars!!"), Some("j")).expect("key");
        assert_eq!(hkdf.0, short.0);
        // 16 UTF-16 units but more UTF-8 bytes: still the settings secret.
        let long = ArtifactTokenKey::resolve(Some("ääääääääääääääää"), Some("j")).expect("key");
        assert_eq!(long.0, "ääääääääääääääää".as_bytes());
        assert!(ArtifactTokenKey::resolve(Some("short"), Some("")).is_err());
        assert_eq!(format!("{long:?}"), "ArtifactTokenKey(<redacted>)");
    }
}
