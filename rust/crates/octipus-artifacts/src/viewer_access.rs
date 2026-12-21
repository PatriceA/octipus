//! `src/core/artifacts/viewer-access.ts`: live `artifact_token` viewers.
//!
//! A viewer token is checked once at gateway auth and stays valid until its
//! `exp`. Deleting an artifact, changing its visibility or revoking a share
//! link moves the artifact's cutoff: tokens issued at or before it are
//! refused. Process-local, like the gateway connections; closing the open
//! viewer connections (close code [`ARTIFACT_ACCESS_CLOSE_CODE`]) is the
//! gateway's, which takes the returned cutoff when it is ported.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use octipus_security::artifact_token::{ArtifactTokenKey, verify};
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::Result;
use crate::repository::{Artifact, get_by_id, get_share_link};

/// Close code for viewer connections whose artifact access changed.
pub const ARTIFACT_ACCESS_CLOSE_CODE: u16 = 4003;

/// Cutoffs older than this are dropped: every token issued before them has expired.
const CUTOFF_RETENTION_SECONDS: i64 = 24 * 60 * 60;

/// Artifact id → cutoff (seconds); the process-wide `revokedAt` map.
#[derive(Debug, Default)]
pub struct ViewerRevocations(Mutex<HashMap<String, i64>>);

impl ViewerRevocations {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, i64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `isArtifactTokenRevoked`: a token for `artifact_id` issued at `iat`.
    #[must_use]
    pub fn is_revoked(&self, artifact_id: &str, iat: f64) -> bool {
        // Cutoffs are Unix seconds, exact in f64.
        #[allow(clippy::cast_precision_loss)]
        self.map()
            .get(artifact_id)
            .is_some_and(|&cutoff| iat <= cutoff as f64)
    }

    /// The cutoff half of `revokeArtifactViewers`: refuse every token of
    /// `artifact_id` issued so far (at `now`, seconds) and forget cutoffs
    /// older than a day.
    pub fn revoke(&self, artifact_id: &str, now: i64) {
        let mut map = self.map();
        map.retain(|_, cutoff| *cutoff >= now - CUTOFF_RETENTION_SECONDS);
        map.insert(artifact_id.to_owned(), now);
    }
}

/// `authorizeArtifactViewerToken` at `now_ms`: the token must be signed for
/// this artifact, unexpired and read-only; issued after the artifact's last
/// access change; for a live artifact in the workspace it was minted in;
/// and, when minted from a share link, that link must still be live.
///
/// # Errors
/// Database failures (a `slid` that is not a uuid fails the query, as in Node).
pub async fn authorize_artifact_viewer_token(
    db: &PgPool,
    revocations: &ViewerRevocations,
    key: &ArtifactTokenKey,
    token: &str,
    artifact_id: &str,
    now_ms: i64,
) -> Result<Option<(Map<String, Value>, Artifact)>> {
    let Some(payload) = verify(token, key, artifact_id, now_ms.div_euclid(1000)) else {
        return Ok(None);
    };
    let iat = payload
        .get("iat")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    if revocations.is_revoked(artifact_id, iat) {
        return Ok(None);
    }
    let Some(artifact) = get_by_id(db, artifact_id).await? else {
        return Ok(None);
    };
    if payload.get("wid").and_then(Value::as_str) != Some(artifact.workspace_id.as_str()) {
        return Ok(None);
    }
    if let Some(slid) = payload.get("slid") {
        // ponytail: a non-string `slid` is refused; Node would query with it
        // and fail. Only a holder of the signing key can produce one.
        let Some(slid) = slid.as_str() else {
            return Ok(None);
        };
        let live = get_share_link(db, slid).await?.is_some_and(|l| {
            l.artifact_id == artifact_id && l.revoked_at.is_none() && l.expires_ms >= now_ms
        });
        if !live {
            return Ok(None);
        }
    }
    Ok(Some((payload, artifact)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoffs() {
        let r = ViewerRevocations::default();
        r.revoke("a", 1_000_000);
        assert!(r.is_revoked("a", 1_000_000.0));
        assert!(!r.is_revoked("a", 1_000_001.0));
        assert!(!r.is_revoked("b", 0.0));
        r.revoke("b", 1_000_000 + CUTOFF_RETENTION_SECONDS + 1);
        assert!(!r.is_revoked("a", 0.0), "day-old cutoff dropped");
    }
}
