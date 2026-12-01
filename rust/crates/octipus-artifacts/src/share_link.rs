//! `src/core/artifacts/share-link.ts`: signed share links. The raw token
//! leaves the server only in the mint response; `sha256(token)` persists.
//! Revocation is immediate (checked on every verify).

use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::repository::{create_share_link, find_share_link_by_hash};
use crate::{Error, Result, now_ms};
use octipus_security::crypto::{generate_token, sha256_hex};

/// Longest lifetime of a link (30 days); the shortest is a minute.
const MAX_TTL_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;

/// `new Date(now + Math.min(Math.max(ttl, 60), MAX) * 1000).getTime()`:
/// fractional TTLs keep their milliseconds, the Date truncates the rest;
/// a NaN TTL gives an Invalid Date, which Node fails to store.
fn expiry_ms(now: i64, ttl_seconds: f64) -> Result<i64> {
    if ttl_seconds.is_nan() {
        return Err(Error::InvalidTtl);
    }
    let ttl = ttl_seconds.clamp(60.0, MAX_TTL_SECONDS);
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    Ok((now as f64 + ttl * 1000.0).trunc() as i64)
}

/// `MintedShareLink`.
#[derive(Debug, Clone)]
pub struct MintedShareLink {
    pub id: String,
    pub token: String,
    /// `expiresAt.toISOString()`.
    pub expires_at: String,
}

/// `mintShareLink`: a 32-byte hex token, valid `ttl_seconds` clamped to
/// [60 s, 30 days]. `ttl_seconds` is a JS number: fractions are kept.
///
/// # Errors
/// Random source or database failures, a vault template in `scope`, or a
/// NaN `ttl_seconds` ([`Error::InvalidTtl`]).
pub async fn mint_share_link(
    db: &PgPool,
    artifact_id: &str,
    created_by_user_id: &str,
    ttl_seconds: f64,
    scope: Option<&Value>,
) -> Result<MintedShareLink> {
    let expires_ms = expiry_ms(now_ms(), ttl_seconds)?;
    let token = generate_token::<32>()?;
    let token_hash = sha256_hex(token.as_bytes());
    let empty = Value::Object(Map::new());
    let link = create_share_link(
        db,
        artifact_id,
        &token_hash,
        expires_ms,
        created_by_user_id,
        scope.unwrap_or(&empty),
    )
    .await?;
    // Only the hash and the last 4 characters of the token are logged.
    tracing::info!(
        artifact_id,
        link_id = %link.id,
        token_last4 = &token[token.len() - 4..],
        token_hash,
        "artifact.share_link.minted"
    );
    Ok(MintedShareLink {
        id: link.id,
        token,
        expires_at: link.expires_at,
    })
}

/// `VerifiedShareLink`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedShareLink {
    pub artifact_id: String,
    pub scope: Value,
    pub share_link_id: String,
}

/// `verifyShareLinkToken`: the link of `token` when it exists, is not
/// revoked and has not expired.
///
/// # Errors
/// Database failures.
pub async fn verify_share_link_token(
    db: &PgPool,
    token: &str,
) -> Result<Option<VerifiedShareLink>> {
    if token.is_empty() {
        return Ok(None);
    }
    let Some(link) = find_share_link_by_hash(db, &sha256_hex(token.as_bytes())).await? else {
        return Ok(None);
    };
    if link.revoked_at.is_some() || link.expires_ms < now_ms() {
        return Ok(None);
    }
    Ok(Some(VerifiedShareLink {
        artifact_id: link.artifact_id,
        // `scopeJson ?? {}`: the column is NOT NULL, but a stored JSON null reads as null.
        scope: if link.scope_json.is_null() {
            Value::Object(Map::new())
        } else {
            link.scope_json
        },
        share_link_id: link.id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_matches_js_date_arithmetic() {
        let now = 1_700_000_000_123;
        assert_eq!(expiry_ms(now, 90.6).unwrap(), now + 90_600);
        assert_eq!(expiry_ms(now, 60.0005).unwrap(), now + 60_000);
        assert_eq!(expiry_ms(now, 59.9).unwrap(), now + 60_000);
        assert_eq!(expiry_ms(now, -5.5).unwrap(), now + 60_000);
        assert_eq!(expiry_ms(now, f64::INFINITY).unwrap(), now + 2_592_000_000);
        assert_eq!(expiry_ms(now, f64::NEG_INFINITY).unwrap(), now + 60_000);
        assert!(matches!(expiry_ms(now, f64::NAN), Err(Error::InvalidTtl)));
    }
}
