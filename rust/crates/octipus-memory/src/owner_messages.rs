//! Which messages are the owner's own words (src/core/memory/owner-messages.ts):
//! stored `role='user'` rows in one of their sessions, written by them, typed
//! by a person (no `trigger` other than `user`, not `synthetic`), visible, and
//! in the session's current conversation generation. The text is read from
//! the database, never taken from the caller.

use serde_json::Value;
use sqlx::PgPool;

use crate::Error;
use crate::quote_basis::{Cited, OwnerMessage, QuoteRejection, Verified, verify_quotes};

/// `ownerConditions(userId)` with `$1` = the user id.
const OWNER: &str = "m.role = 'user' AND s.user_id = $1::uuid
    AND (m.author_user_id IS NULL OR m.author_user_id = $1::uuid)
    AND coalesce(m.metadata->>'visibility','visible') <> 'internal'
    AND coalesce(m.metadata->>'trigger', 'user') = 'user'
    AND m.metadata->>'synthetic' IS NULL
    AND (m.metadata->>'sessionGeneration' = coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '')
      OR (m.metadata->>'sessionGeneration' IS NULL
        AND (s.context->>'clearedAt' IS NULL OR m.created_at > (s.context->>'clearedAt')::timestamptz)))";

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// `isTypedOwnerRow`: the same rule over a row in hand, without the session
/// and generation checks (whether to send it to the extractor at all).
#[must_use]
pub fn is_typed_owner_row(role: &str, metadata: Option<&Value>) -> bool {
    let meta = |k: &str| metadata.and_then(|m| m.get(k)).filter(|v| !v.is_null());
    let truthy = |v: Option<&Value>| {
        v.is_some_and(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
    };
    role == "user"
        && meta("trigger").is_none_or(|t| t.as_str() == Some("user"))
        && meta("visibility").is_none_or(|v| v.as_str() != Some("internal"))
        && !truthy(meta("synthetic"))
}

/// `loadOwnerMessages`: the cited messages that are this user's own words;
/// unknown, foreign and malformed ids are absent.
///
/// # Errors
/// A failed query.
pub async fn load_owner_messages(
    db: &PgPool,
    user_id: &str,
    ids: &[String],
) -> Result<Vec<OwnerMessage>, Error> {
    let mut wanted: Vec<&str> = Vec::new();
    for id in ids {
        if is_uuid(id) && !wanted.contains(&id.as_str()) {
            wanted.push(id);
        }
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT m.id::text, m.content FROM messages m JOIN sessions s ON m.session_id = s.id
         WHERE m.id = ANY($2::text[]::uuid[]) AND {OWNER}"
    );
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(&wanted)
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, text)| OwnerMessage { id, text })
        .collect())
}

/// `loadRecentOwnerMessages`: the owner's latest messages in one of their
/// sessions, newest first (default 20) — what `remember_this` may quote.
///
/// # Errors
/// A failed query.
pub async fn load_recent_owner_messages(
    db: &PgPool,
    user_id: &str,
    session_id: &str,
    limit: Option<i64>,
) -> Result<Vec<OwnerMessage>, Error> {
    if !is_uuid(session_id) {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT m.id::text, m.content FROM messages m JOIN sessions s ON m.session_id = s.id
         WHERE m.session_id = $2::uuid AND {OWNER} ORDER BY m.created_at DESC LIMIT $3"
    );
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(session_id)
        .bind(limit.unwrap_or(20))
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, text)| OwnerMessage { id, text })
        .collect())
}

/// Accepted and rejected candidates of `verify_owner_quotes`.
pub type Verdicts<T> = (Vec<Verified<T>>, Vec<(T, QuoteRejection)>);

/// `verifyOwnerQuotes`: keep the candidates whose quote is in a cited owner
/// message; rejections are logged by reason, never by quote.
///
/// # Errors
/// A failed query.
pub async fn verify_owner_quotes<T: Cited + Clone>(
    db: &PgPool,
    user_id: &str,
    candidates: &[T],
) -> Result<Verdicts<T>, Error> {
    if candidates.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let ids: Vec<String> = candidates
        .iter()
        .flat_map(|c| c.source_message_ids().iter().cloned())
        .collect();
    let owner = load_owner_messages(db, user_id, &ids).await?;
    let (accepted, rejected) = verify_quotes(candidates, &owner);
    if !rejected.is_empty() {
        let reasons: Vec<QuoteRejection> = rejected.iter().map(|(_, r)| *r).collect();
        tracing::info!(
            user_id,
            rejected = ?reasons,
            kept = accepted.len(),
            "memory: dropped candidates not backed by a quote from the owner's own messages"
        );
    }
    Ok((accepted, rejected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_owner_rows() {
        assert!(is_typed_owner_row("user", None));
        assert!(is_typed_owner_row(
            "user",
            Some(&json!({ "trigger": "user" }))
        ));
        assert!(!is_typed_owner_row(
            "user",
            Some(&json!({ "trigger": "schedule" }))
        ));
        assert!(!is_typed_owner_row(
            "user",
            Some(&json!({ "visibility": "internal" }))
        ));
        assert!(!is_typed_owner_row(
            "user",
            Some(&json!({ "synthetic": true }))
        ));
        assert!(is_typed_owner_row(
            "user",
            Some(&json!({ "synthetic": false }))
        ));
        assert!(!is_typed_owner_row("assistant", None));
        assert!(is_uuid("11111111-1111-4111-8111-11111111111A"));
        assert!(!is_uuid("m1"));
    }
}
