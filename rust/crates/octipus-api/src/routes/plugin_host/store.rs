//! The per-user plugin store (src/plugins/packages/store.ts,
//! src/db/repositories/plugin-store-repository.ts) and its aggregate audit
//! (src/plugins/packages/store-audit.ts).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};

use super::authz::{LIMITS, Out, audit};
use super::{HostGrant, now_ms};
use crate::pipeline::Failure;

const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_VALUE_DEPTH: usize = 128;
const MAX_LIST: i64 = 1000;
const ENTRY_OVERHEAD_BYTES: i64 = 128;
const MAX_ENTRIES: i64 = 10_000;
const DEFAULT_QUOTA_BYTES: i64 = 5 * 1024 * 1024;

/// Whose store a call reaches (`StoreScope`).
pub(crate) struct StoreScope<'a> {
    pub(crate) pkg: &'a str,
    pub(crate) user_id: &'a str,
    /// The shared space it ran in; `None`: the user's personal workspace.
    pub(crate) workspace_id: Option<&'a str>,
}

/// A store refusal (`{ ok: false, status, code, error, current? }`).
fn fail(status: StatusCode, code: &str, error: impl Into<String>) -> Out {
    Out::refuse(status, error, code)
}

fn not_found() -> Out {
    fail(StatusCode::NOT_FOUND, "not_found", "No such key")
}

/// `storeKeyProblem`.
fn key_problem(key: &str) -> Option<&'static str> {
    let ok_chars = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
    };
    if !(1..=200).contains(&key.len()) || !ok_chars(key) {
        return Some("A key is 1-200 letters, digits and . _ : / -");
    }
    key.split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
        .then_some("A key has no empty, \".\" or \"..\" segment between its slashes")
}

/// `encodeStoreValue`: the JSON stored, or the refusal.
fn encode(value: &Value) -> Result<String, Box<Out>> {
    let json = value.to_string();
    let invalid = |e: &str| fail(StatusCode::BAD_REQUEST, "invalid_value", e);
    let (mut depth, mut in_string, mut escaped) = (0_usize, false, false);
    for c in json.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if c == b'"' {
            in_string = true;
        } else if c == b'[' || c == b'{' {
            depth += 1;
            if depth > MAX_VALUE_DEPTH {
                return Err(Box::new(invalid("The value is too deeply nested")));
            }
        } else if c == b']' || c == b'}' {
            depth = depth.saturating_sub(1);
        }
    }
    if json.contains("\\u0000") {
        return Err(Box::new(invalid(
            "The value may not contain a NUL character",
        )));
    }
    if json.len() > MAX_VALUE_BYTES {
        return Err(Box::new(too_large()));
    }
    Ok(json)
}

fn too_large() -> Out {
    fail(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        format!("A value is at most {MAX_VALUE_BYTES} bytes of JSON"),
    )
}

/// `storeKeyFromPath`: the path after the marker, decoded once (`''` when it does not decode).
pub(crate) fn key_from_path(path: &str, marker: &str) -> String {
    let Some(at) = path.find(marker) else {
        return String::new();
    };
    decode_uri_component(&path[at + marker.len()..]).unwrap_or_default()
}

/// `decodeURIComponent`: `None` on a malformed escape or invalid UTF-8.
fn decode_uri_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `storeWriteLimit`: 30 in a burst, 5 a second, per package and user (shared with the page).
pub(crate) fn store_write_limit(pkg: &str, user_id: &str) -> Result<(), i64> {
    LIMITS.check(
        &format!("plugin-store-write:{pkg}:{user_id}"),
        30.0,
        5.0,
        now_ms(),
    )
}

fn level_of(l: i16) -> u8 {
    u8::try_from(l).unwrap_or(4)
}

/// `storeGet`: `(value, version, level)`.
pub(crate) async fn get(
    db: &PgPool,
    s: &StoreScope<'_>,
    key: &str,
    max_protection: u8,
) -> Result<Result<(Value, i32, u8), Out>, Failure> {
    if let Some(p) = key_problem(key) {
        return Ok(Err(fail(StatusCode::BAD_REQUEST, "invalid_key", p)));
    }
    let row: Option<(String, i32, i16)> = sqlx::query_as(
        "SELECT value::text, version, protection_level FROM plugin_store
         WHERE package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid AND key = $4
         LIMIT 1",
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .bind(s.workspace_id)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some((v, version, l)) if level_of(l) <= max_protection => Ok((
            serde_json::from_str(&v).map_err(|e| Failure::internal(e.to_string()))?,
            version,
            level_of(l),
        )),
        _ => Err(not_found()),
    })
}

/// `storeList`: `({keys, truncated}, highest level handed over)`.
pub(crate) async fn list(
    db: &PgPool,
    s: &StoreScope<'_>,
    prefix: Option<&str>,
    limit: Option<f64>,
    max_protection: u8,
) -> Result<Result<(Value, u8), Out>, Failure> {
    let prefix = prefix.filter(|p| !p.is_empty());
    if prefix.is_some_and(|p| {
        p.len() > 200
            || !p
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
    }) {
        return Ok(Err(fail(
            StatusCode::BAD_REQUEST,
            "invalid_prefix",
            "A prefix is at most 200 letters, digits and . _ : / -",
        )));
    }
    // `Math.min(MAX, Math.max(1, Math.floor(limit ?? 100) || 100))`.
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit
        .map(f64::floor)
        .filter(|n| *n != 0.0 && !n.is_nan())
        .map_or(100, |n| n.clamp(1.0, 1000.0) as i64)
        .min(MAX_LIST);
    let like = prefix.map(|p| {
        let mut e = String::new();
        for c in p.chars() {
            if matches!(c, '%' | '_' | '\\') {
                e.push('\\');
            }
            e.push(c);
        }
        e + "%"
    });
    let rows: Vec<(String, i32, i32, i16, String)> = sqlx::query_as(
        r#"SELECT key, size_bytes, version, protection_level,
             to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
           FROM plugin_store
           WHERE package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid
             AND protection_level <= $4 AND ($5::text IS NULL OR key LIKE $5)
           ORDER BY key ASC LIMIT $6"#,
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .bind(s.workspace_id)
    .bind(i16::from(max_protection))
    .bind(like)
    .bind(limit + 1)
    .fetch_all(db)
    .await?;
    let truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    let page = &rows[..rows.len().min(usize::try_from(limit).unwrap_or(0))];
    let level = page.iter().map(|r| level_of(r.3)).max().unwrap_or(1).max(1);
    let keys: Vec<Value> = page
        .iter()
        .map(|(k, size, version, _, at)| json!({ "key": k, "size": size, "version": version, "updatedAt": at }))
        .collect();
    Ok(Ok((json!({ "keys": keys, "truncated": truncated }), level)))
}

async fn lock_user(
    tx: &mut Transaction<'_, Postgres>,
    pkg: &str,
    user: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("plugin-store:{pkg}:{user}"))
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn add_usage(
    tx: &mut Transaction<'_, Postgres>,
    s: &StoreScope<'_>,
    bytes: i64,
    entries: i32,
) -> Result<(), sqlx::Error> {
    if bytes == 0 && entries == 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO plugin_store_usage (package_name, user_id, workspace_id, bytes, entries)
         VALUES ($1, $2::uuid, $3::uuid, greatest(0, $4::bigint), greatest(0, $5::int))
         ON CONFLICT (package_name, user_id, workspace_id) DO UPDATE SET
           bytes = greatest(0, plugin_store_usage.bytes + $4::bigint),
           entries = greatest(0, plugin_store_usage.entries + $5::int)",
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .bind(s.workspace_id)
    .bind(bytes)
    .bind(entries)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

/// `storeQuotaOf`: `None` when the package declares no store or is not installed.
async fn quota_of(db: &PgPool, pkg: &str) -> Result<Option<i64>, Failure> {
    let manifest: Option<String> =
        sqlx::query_scalar("SELECT manifest::text FROM plugin_packages WHERE name = $1 LIMIT 1")
            .bind(pkg)
            .fetch_optional(db)
            .await?;
    let manifest = manifest
        .map(|m| serde_json::from_str::<Value>(&m))
        .transpose()
        .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(manifest.and_then(|m| {
        let store = m
            .get("store")
            .filter(|s| !s.is_null() && *s != &Value::Bool(false))?;
        Some(
            store
                .get("quotaBytes")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_QUOTA_BYTES),
        )
    }))
}

/// `storePut`: the version, or the refusal; with the level of the entry that was there.
// One transaction, kept in the repository's order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn put(
    db: &PgPool,
    s: &StoreScope<'_>,
    key: &str,
    body: &Map<String, Value>,
    call_level: u8,
    max_protection: u8,
) -> Result<(Result<i32, Out>, Option<u8>), Failure> {
    if let Some(p) = key_problem(key) {
        return Ok((Err(fail(StatusCode::BAD_REQUEST, "invalid_key", p)), None));
    }
    let Some(value) = body.get("value") else {
        return Ok((
            Err(fail(
                StatusCode::BAD_REQUEST,
                "invalid_value",
                "The body is { value, ifVersion? }",
            )),
            None,
        ));
    };
    // Validated as a whole number by the route schema.
    #[allow(clippy::cast_possible_truncation)]
    let if_version = body
        .get("ifVersion")
        .and_then(Value::as_f64)
        .map(|v| v as i64);
    let json = match encode(value) {
        Ok(j) => j,
        Err(out) => return Ok((Err(*out), None)),
    };
    let Some(quota) = quota_of(db, s.pkg).await? else {
        return Ok((
            Err(fail(
                StatusCode::FORBIDDEN,
                "no_store",
                "This package declares no store",
            )),
            None,
        ));
    };
    let mut tx = db.begin().await?;
    lock_user(&mut tx, s.pkg, s.user_id).await?;
    let current: Option<(i32, i32, i16)> = sqlx::query_as(
        "SELECT version, size_bytes, protection_level FROM plugin_store
         WHERE package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid AND key = $4
         LIMIT 1",
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .bind(s.workspace_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_some_and(|c| level_of(c.2) > max_protection) {
        return Ok((Err(not_found()), None));
    }
    let previous = current.map(|c| level_of(c.2));
    let refused = |out: Out| Ok((Err(out), previous));
    let current_version = current.map_or(0, |c| c.0);
    if let Some(want) = if_version
        && i64::from(current_version) != want
    {
        let mut out = fail(
            StatusCode::CONFLICT,
            "version_conflict",
            format!("The entry is at version {current_version}, not {want}"),
        );
        out.body["current"] = current_version.into();
        return refused(out);
    }
    let serialised: i32 = sqlx::query_scalar("SELECT octet_length(($1::jsonb)::text)::int")
        .bind(&json)
        .fetch_one(&mut *tx)
        .await?;
    if usize::try_from(serialised).unwrap_or(usize::MAX) > MAX_VALUE_BYTES {
        return refused(too_large());
    }
    let size = ENTRY_OVERHEAD_BYTES + i64::try_from(key.len()).unwrap_or(0) + i64::from(serialised);
    let (bytes, entries): (i64, i64) = sqlx::query_as(
        "SELECT coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint
         FROM plugin_store_usage WHERE package_name = $1 AND user_id = $2::uuid",
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if current.is_none() && entries >= MAX_ENTRIES {
        return refused(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_many_entries",
            format!(
                "You keep at most {MAX_ENTRIES} entries in this package's store; delete some first"
            ),
        ));
    }
    let old_size = current.map_or(0, |c| i64::from(c.1));
    if bytes - old_size + size > quota && size > old_size {
        return refused(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "quota",
            format!("This would take your data of this package over its quota of {quota} bytes"),
        ));
    }
    let level = i16::from(call_level.clamp(1, 4).max(previous.unwrap_or(1)));
    let size32 = i32::try_from(size).unwrap_or(i32::MAX);
    let version: i32 = if current.is_some() {
        let v = sqlx::query_scalar(
            "UPDATE plugin_store SET value = $5::jsonb, size_bytes = $6, protection_level = $7,
               version = version + 1, updated_at = now()
             WHERE package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid AND key = $4
             RETURNING version",
        )
        .bind(s.pkg)
        .bind(s.user_id)
        .bind(s.workspace_id)
        .bind(key)
        .bind(&json)
        .bind(size32)
        .bind(level)
        .fetch_one(&mut *tx)
        .await?;
        add_usage(&mut tx, s, size - old_size, 0).await?;
        v
    } else {
        let v = sqlx::query_scalar(
            "INSERT INTO plugin_store (package_name, user_id, workspace_id, key, value, size_bytes, protection_level, version)
             VALUES ($1, $2::uuid, $3::uuid, $4, $5::jsonb, $6, $7, 1) RETURNING version",
        )
        .bind(s.pkg)
        .bind(s.user_id)
        .bind(s.workspace_id)
        .bind(key)
        .bind(&json)
        .bind(size32)
        .bind(level)
        .fetch_one(&mut *tx)
        .await?;
        add_usage(&mut tx, s, size, 1).await?;
        v
    };
    tx.commit().await?;
    Ok((Ok(version), previous))
}

/// `storeDelete`: the level of the entry deleted, or not found.
pub(crate) async fn delete(
    db: &PgPool,
    s: &StoreScope<'_>,
    key: &str,
    max_protection: u8,
) -> Result<Result<u8, Out>, Failure> {
    if let Some(p) = key_problem(key) {
        return Ok(Err(fail(StatusCode::BAD_REQUEST, "invalid_key", p)));
    }
    let mut tx = db.begin().await?;
    lock_user(&mut tx, s.pkg, s.user_id).await?;
    let row: Option<(i32, i16)> = sqlx::query_as(
        "DELETE FROM plugin_store
         WHERE package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid
           AND key = $4 AND protection_level <= $5
         RETURNING size_bytes, protection_level",
    )
    .bind(s.pkg)
    .bind(s.user_id)
    .bind(s.workspace_id)
    .bind(key)
    .bind(i16::from(max_protection))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((size, level)) = row else {
        return Ok(Err(not_found()));
    };
    add_usage(&mut tx, s, -i64::from(size), -1).await?;
    tx.commit().await?;
    Ok(Ok(level_of(level)))
}

// ── Aggregate audit (store-audit.ts) ─────────────────────────────────────

/// One row per kind per this window.
pub(crate) const STORE_AUDIT_WINDOW_MS: i64 = 60_000;
const MAX_KINDS: usize = 5000;

struct Pending {
    count: u64,
    since: i64,
    db: PgPool,
    grant: Arc<HostGrant>,
    op: &'static str,
    status: u16,
    details: Map<String, Value>,
}

static KINDS: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Mutex::default);
static TIMER: AtomicBool = AtomicBool::new(false);

fn kinds() -> std::sync::MutexGuard<'static, HashMap<String, Pending>> {
    KINDS.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn write_row(p: &Pending, count: u64) {
    let mut d = p.details.clone();
    d.insert("count".into(), count.into());
    d.insert("windowMs".into(), STORE_AUDIT_WINDOW_MS.into());
    d.insert("aggregated".into(), true.into());
    audit(&p.db, Some(&p.grant), &p.grant.plugin, p.op, p.status, d).await;
}

/// Write the pending counts (`onlyDue`: of kinds whose window ended).
pub(crate) async fn flush(only_due: bool, now: i64) {
    let due: Vec<(Pending, u64)> = {
        let mut map = kinds();
        map.values_mut()
            .filter(|e| e.count > 0 && (!only_due || now - e.since >= STORE_AUDIT_WINDOW_MS))
            .map(|e| {
                let n = std::mem::take(&mut e.count);
                e.since = now;
                (
                    Pending {
                        count: 0,
                        since: now,
                        db: e.db.clone(),
                        grant: Arc::clone(&e.grant),
                        op: e.op,
                        status: e.status,
                        details: e.details.clone(),
                    },
                    n,
                )
            })
            .collect()
    };
    for (p, n) in due {
        write_row(&p, n).await;
    }
}

/// `auditStoreAggregate`: one row per (package, user, op, status, code) per minute.
pub(crate) async fn audit_aggregate(
    db: &PgPool,
    grant: &Arc<HostGrant>,
    op: &'static str,
    status: u16,
    details: Map<String, Value>,
) {
    let now = now_ms();
    let code = details.get("code").and_then(Value::as_str).unwrap_or("");
    let kind = [
        grant.plugin.as_str(),
        &grant.user_id,
        op,
        &status.to_string(),
        code,
    ]
    .join("\n");
    let fresh = Pending {
        count: 0,
        since: now,
        db: db.clone(),
        grant: Arc::clone(grant),
        op,
        status,
        details,
    };
    let (count, overflow) = {
        let mut map = kinds();
        if let Some(e) = map.get_mut(&kind)
            && now - e.since < STORE_AUDIT_WINDOW_MS
        {
            e.count += 1;
            e.grant = fresh.grant;
            e.details = fresh.details;
            drop(map);
            ensure_timer();
            return;
        }
        let count = 1 + map.get(&kind).map_or(0, |e| e.count);
        let overflow = !map.contains_key(&kind) && map.len() >= MAX_KINDS;
        (count, overflow)
    };
    if overflow {
        flush(false, now).await;
        kinds().clear();
    }
    write_row(&fresh, count).await;
    kinds().insert(kind, fresh);
}

/// The window's timer (`ensureTimer`): writes the counts of ended windows.
fn ensure_timer() {
    if TIMER.swap(true, Ordering::SeqCst) || tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async {
        #[allow(clippy::cast_sign_loss)]
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(
            STORE_AUDIT_WINDOW_MS as u64,
        ));
        tick.tick().await;
        loop {
            tick.tick().await;
            flush(true, now_ms()).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_values_and_paths() {
        assert_eq!(key_problem("a/b.c:d-e_f"), None);
        assert!(key_problem("").is_some());
        assert!(key_problem("a//b").is_some());
        assert!(key_problem("a/../b").is_some());
        assert!(key_problem("a b").is_some());
        assert!(encode(&json!({"a": [1, "x]]]"]})).is_ok());
        let mut deep = json!(1);
        for _ in 0..129 {
            deep = json!([deep]);
        }
        assert_eq!(
            encode(&deep).unwrap_err().status,
            Some(StatusCode::BAD_REQUEST)
        );
        assert!(encode(&json!("a\u{0}b")).is_err());
        assert_eq!(
            encode(&json!("x".repeat(70_000))).unwrap_err().status,
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );
        assert_eq!(
            key_from_path("/api/plugin-host/store/a%2Fb/c", "/plugin-host/store/"),
            "a/b/c"
        );
        assert_eq!(
            key_from_path("/api/plugin-host/store/%zz", "/plugin-host/store/"),
            ""
        );
    }
}
