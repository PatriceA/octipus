//! `kv_store`, the cache Node and Rust share: the statements of
//! `PostgresStorageProvider` (src/db/storage/postgres-provider.ts), so a key
//! written by either side reads the same on the other.
//!
//! These are the raw-key operations (`getRaw`, `setRaw`, …). A Node
//! `createCache(prefix)` stores `<prefix>:<key>`; callers add the prefix.
//! Expiry is enforced on read; [`sweep`] only reclaims space.

use sqlx::PgPool;

/// TTLs travel as Postgres `int`, as in Node's statements.
fn secs(ttl_secs: i64) -> i32 {
    i32::try_from(ttl_secs).unwrap_or(if ttl_secs < 0 { i32::MIN } else { i32::MAX })
}

/// Live value of `key` (`readKey`).
///
/// # Errors
/// The database error.
pub async fn get(db: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT value FROM kv_store WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(key)
    .fetch_optional(db)
    .await
}

/// `writeKey`: `ttl_secs <= 0` stores without expiry.
///
/// # Errors
/// The database error.
pub async fn set(db: &PgPool, key: &str, value: &str, ttl_secs: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at)
         VALUES ($1, $2, CASE WHEN $3::int > 0 THEN now() + make_interval(secs => $3::int) ELSE NULL END)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
    )
    .bind(key)
    .bind(value)
    .bind(secs(ttl_secs))
    .execute(db)
    .await
    .map(drop)
}

/// # Errors
/// The database error.
pub async fn delete(db: &PgPool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM kv_store WHERE key = $1")
        .bind(key)
        .execute(db)
        .await
        .map(drop)
}

/// Atomic `increment(key, by)`; an expired counter restarts without expiry.
///
/// # Errors
/// The database error.
pub async fn increment(db: &PgPool, key: &str, by: i64) -> Result<i64, sqlx::Error> {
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
    .bind(by.to_string())
    .fetch_one(db)
    .await?;
    Ok(value.parse().unwrap_or(by))
}

/// # Errors
/// The database error.
pub async fn expire(db: &PgPool, key: &str, ttl_secs: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE kv_store SET expires_at = now() + make_interval(secs => $2) WHERE key = $1")
        .bind(key)
        .bind(secs(ttl_secs))
        .execute(db)
        .await
        .map(drop)
}

/// Seconds left: `-2` absent or expired, `-1` no expiry (`ttl`).
///
/// # Errors
/// The database error.
pub async fn ttl(db: &PgPool, key: &str) -> Result<i64, sqlx::Error> {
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

/// `takeRaw`: read and delete in one statement (Redis `GETDEL`). Of two
/// concurrent callers exactly one gets the live value; an expired row is
/// deleted too but yields `None`.
///
/// # Errors
/// The database error.
pub async fn take(db: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "DELETE FROM kv_store WHERE key = $1
         RETURNING value, (expires_at IS NULL OR expires_at > now()) AS live",
    )
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|(value, live)| live.then_some(value)))
}

/// `setRawIfAbsent`: set only when absent or expired; `true` when this call
/// set it. The cross-process claim primitive.
///
/// # Errors
/// The database error.
pub async fn set_if_absent(
    db: &PgPool,
    key: &str,
    value: &str,
    ttl_secs: i64,
) -> Result<bool, sqlx::Error> {
    claim(db, key, value, ttl_secs, false).await
}

/// `setRawIfAbsentOrEqual`: like [`set_if_absent`], and also renews a key
/// that already holds exactly `value`.
///
/// # Errors
/// The database error.
pub async fn set_if_absent_or_equal(
    db: &PgPool,
    key: &str,
    value: &str,
    ttl_secs: i64,
) -> Result<bool, sqlx::Error> {
    claim(db, key, value, ttl_secs, true).await
}

async fn claim(
    db: &PgPool,
    key: &str,
    value: &str,
    ttl_secs: i64,
    or_equal: bool,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as(
        "INSERT INTO kv_store (key, value, expires_at)
         VALUES ($1, $2, CASE WHEN $3::int > 0 THEN now() + make_interval(secs => $3::int) ELSE NULL END)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
           WHERE ($4 AND kv_store.value = EXCLUDED.value)
              OR (kv_store.expires_at IS NOT NULL AND kv_store.expires_at <= now())
         RETURNING key",
    )
    .bind(key)
    .bind(value)
    .bind(secs(ttl_secs))
    .bind(or_equal)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// Delete expired keys (Node sweeps every 60 s). Correctness never depends
/// on it: every read filters on `expires_at`.
///
/// # Errors
/// The database error.
pub async fn sweep(db: &PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM kv_store WHERE expires_at IS NOT NULL AND expires_at <= now()")
        .execute(db)
        .await
        .map(|r| r.rows_affected())
}
