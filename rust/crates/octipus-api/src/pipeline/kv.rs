//! `kv_store`, the cache Node and Rust share: the statements of
//! `PostgresStorageProvider` (src/db/storage/postgres-provider.ts), so a key
//! written by either side reads the same on the other.

use sqlx::PgPool;

/// Live value of `key` (`readKey`).
pub(crate) async fn get(db: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT value FROM kv_store WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(key)
    .fetch_optional(db)
    .await
}

/// `writeKey`: `ttl_secs <= 0` stores without expiry.
pub(crate) async fn set(
    db: &PgPool,
    key: &str,
    value: &str,
    ttl_secs: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at)
         VALUES ($1, $2, CASE WHEN $3::int > 0 THEN now() + make_interval(secs => $3::int) ELSE NULL END)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
    )
    .bind(key)
    .bind(value)
    .bind(i32::try_from(ttl_secs).unwrap_or(i32::MAX))
    .execute(db)
    .await
    .map(drop)
}

pub(crate) async fn delete(db: &PgPool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM kv_store WHERE key = $1")
        .bind(key)
        .execute(db)
        .await
        .map(drop)
}

/// Atomic `increment(key, 1)`; an expired counter restarts without expiry.
pub(crate) async fn increment(db: &PgPool, key: &str) -> Result<i64, sqlx::Error> {
    let value: String = sqlx::query_scalar(
        "INSERT INTO kv_store (key, value, expires_at)
         VALUES ($1, $2::text, NULL)
         ON CONFLICT (key) DO UPDATE SET
           value = (CASE
             WHEN kv_store.expires_at IS NOT NULL AND kv_store.expires_at <= now() THEN 0
             ELSE COALESCE(NULLIF(regexp_replace(kv_store.value, '[^0-9-]', '', 'g'), '')::bigint, 0)
           END + $2::bigint)::text,
           expires_at = CASE
             WHEN kv_store.expires_at IS NOT NULL AND kv_store.expires_at <= now() THEN NULL
             ELSE kv_store.expires_at
           END
         RETURNING value",
    )
    .bind(key)
    .bind("1")
    .fetch_one(db)
    .await?;
    Ok(value.parse().unwrap_or(1))
}

pub(crate) async fn expire(db: &PgPool, key: &str, ttl_secs: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE kv_store SET expires_at = now() + make_interval(secs => $2) WHERE key = $1")
        .bind(key)
        .bind(i32::try_from(ttl_secs).unwrap_or(i32::MAX))
        .execute(db)
        .await
        .map(drop)
}

/// Seconds left: `-2` absent or expired, `-1` no expiry (`ttl`).
pub(crate) async fn ttl(db: &PgPool, key: &str) -> Result<i64, sqlx::Error> {
    let row: Option<(Option<f64>,)> = sqlx::query_as(
        "SELECT CEIL(EXTRACT(EPOCH FROM (expires_at - now())))::float8 FROM kv_store
         WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(key)
    .fetch_optional(db)
    .await?;
    #[allow(clippy::cast_possible_truncation)] // whole seconds of a short TTL
    Ok(match row {
        Some((None,)) => -1,
        Some((Some(s),)) if s > 0.0 => s as i64,
        _ => -2,
    })
}
