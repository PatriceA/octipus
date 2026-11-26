//! `kv_queue`, the job queue Node and Rust share: the statements of
//! `PostgresStorageProvider.createQueue` (src/db/storage/postgres-provider.ts).
//! An item pushed by either side is popped by the other in the same order.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sqlx::PgPool;

/// Epoch milliseconds, the clock `queueScore` uses (`Date.now()`).
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `queueScore` (src/db/storage/types.ts): push time pulled forward a second
/// per priority point; a future `not_before` (epoch ms) replaces it with the
/// due time.
#[must_use]
pub fn score(priority: i64, not_before: Option<i64>, now: i64) -> i64 {
    match not_before {
        Some(due) if due > now => due,
        _ => now.saturating_sub(priority.saturating_mul(1000)),
    }
}

/// Push `item` as JSON (`JSON.stringify(item)`).
///
/// # Errors
/// The database error.
pub async fn push(
    db: &PgPool,
    queue: &str,
    item: &Value,
    priority: i64,
    not_before: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO kv_queue (queue, score, payload) VALUES ($1, $2, $3)")
        .bind(queue)
        .bind(score(priority, not_before, now_ms()))
        .bind(item.to_string())
        .execute(db)
        .await
        .map(drop)
}

/// Take the first item (lowest score, then push order). With `due_by`, only
/// an item whose score is at or before it. `FOR UPDATE SKIP LOCKED`: two
/// concurrent pops never take the same row.
///
/// # Errors
/// The database error.
pub async fn pop(
    db: &PgPool,
    queue: &str,
    due_by: Option<i64>,
) -> Result<Option<Value>, sqlx::Error> {
    let payload: Option<String> = sqlx::query_scalar(
        "DELETE FROM kv_queue WHERE id = (
           SELECT id FROM kv_queue WHERE queue = $1 AND ($2::bigint IS NULL OR score <= $2::bigint)
           ORDER BY score ASC, seq ASC
           FOR UPDATE SKIP LOCKED
           LIMIT 1
         ) RETURNING payload",
    )
    .bind(queue)
    .bind(due_by)
    .fetch_optional(db)
    .await?;
    Ok(payload.map(|p| parse_payload(&p)))
}

/// The payload's `type` when it is a JSON object, else NULL (a payload that
/// is not JSON never fails the statement).
const PAYLOAD_TYPE: &str =
    "CASE WHEN pg_input_is_valid(payload, 'jsonb') THEN payload::jsonb->>'type' END";

/// [`pop`], restricted to items whose `type` is one of `types`: a consumer
/// that runs only some task types leaves the others queued for their owner.
///
/// # Errors
/// The database error.
pub async fn pop_of_types(
    db: &PgPool,
    queue: &str,
    due_by: i64,
    types: &[String],
) -> Result<Option<Value>, sqlx::Error> {
    let payload: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "DELETE FROM kv_queue WHERE id = (
           SELECT id FROM kv_queue WHERE queue = $1 AND score <= $2 AND {PAYLOAD_TYPE} = ANY($3)
           ORDER BY score ASC, seq ASC
           FOR UPDATE SKIP LOCKED
           LIMIT 1
         ) RETURNING payload"
    )))
    .bind(queue)
    .bind(due_by)
    .bind(types)
    .fetch_optional(db)
    .await?;
    Ok(payload.map(|p| parse_payload(&p)))
}

/// [`peek`], restricted like [`pop_of_types`].
///
/// # Errors
/// The database error.
pub async fn peek_of_types(
    db: &PgPool,
    queue: &str,
    types: &[String],
) -> Result<Option<Value>, sqlx::Error> {
    let payload: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT payload FROM kv_queue WHERE queue = $1 AND {PAYLOAD_TYPE} = ANY($2)
          ORDER BY score ASC, seq ASC LIMIT 1"
    )))
    .bind(queue)
    .bind(types)
    .fetch_optional(db)
    .await?;
    Ok(payload.map(|p| parse_payload(&p)))
}

/// # Errors
/// The database error.
pub async fn peek(db: &PgPool, queue: &str) -> Result<Option<Value>, sqlx::Error> {
    let payload: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM kv_queue WHERE queue = $1 ORDER BY score ASC, seq ASC LIMIT 1",
    )
    .bind(queue)
    .fetch_optional(db)
    .await?;
    Ok(payload.map(|p| parse_payload(&p)))
}

/// # Errors
/// The database error.
pub async fn length(db: &PgPool, queue: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM kv_queue WHERE queue = $1")
        .bind(queue)
        .fetch_one(db)
        .await
}

/// # Errors
/// The database error.
pub async fn clear(db: &PgPool, queue: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM kv_queue WHERE queue = $1")
        .bind(queue)
        .execute(db)
        .await
        .map(drop)
}

/// `parsePayload`: JSON when it parses, else the raw string.
pub(crate) fn parse_payload(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_follows_queue_score() {
        assert_eq!(score(0, None, 10_000), 10_000);
        assert_eq!(score(2, None, 10_000), 8_000);
        assert_eq!(score(-1, None, 10_000), 11_000);
        // Future due time wins over priority; a past one is ignored.
        assert_eq!(score(5, Some(20_000), 10_000), 20_000);
        assert_eq!(score(1, Some(5_000), 10_000), 9_000);
        assert_eq!(score(1, Some(10_000), 10_000), 9_000);
    }

    #[test]
    fn score_is_total_at_integer_extremes_and_due_time_still_wins() {
        assert_eq!(score(i64::MAX, None, 0), -i64::MAX);
        assert_eq!(score(i64::MIN, None, 0), i64::MAX);
        assert_eq!(score(1, None, i64::MIN), i64::MIN);
        assert_eq!(score(-1, None, i64::MAX), i64::MAX);
        assert_eq!(score(i64::MAX, Some(101), 100), 101);
        assert_eq!(score(i64::MIN, Some(100), 100), i64::MAX);
    }

    #[test]
    fn payload_preserves_null_scalars_empty_text_and_invalid_json() {
        assert_eq!(parse_payload("null"), Value::Null);
        assert_eq!(parse_payload("false"), Value::Bool(false));
        assert_eq!(parse_payload("0"), serde_json::json!(0));
        assert_eq!(parse_payload("[]"), serde_json::json!([]));
        for raw in ["", " ", "{", "01", "NaN", "undefined"] {
            assert_eq!(parse_payload(raw), Value::String(raw.into()));
        }
    }

    #[test]
    fn payload_is_json_or_raw_text() {
        assert_eq!(parse_payload(r#"{"a":1}"#), serde_json::json!({"a": 1}));
        assert_eq!(parse_payload("not json"), Value::String("not json".into()));
    }
}
