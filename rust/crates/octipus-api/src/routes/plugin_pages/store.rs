//! The per-user plugin store (src/plugins/packages/store.ts on
//! src/db/repositories/plugin-store-repository.ts) and the page's routes to it
//! (`/api/plugins/{name}/store[/{*}]`). The store functions are the host
//! API's too (`/api/plugin-host/store`).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    Out, Params, audit, body_object, db, effective_max_protection, find_row, granted_host_scopes,
    invalid, is_shared, limited, max_len, ok, param, protection_approval, query_map, reply,
    rest_after, run_problem, runtime, user_denied, user_id, with_header, workspace_id,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};

pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_VALUE_DEPTH: usize = 128;
pub(crate) const MAX_LIST: i64 = 1000;
pub(crate) const ENTRY_OVERHEAD_BYTES: i64 = 128;
pub(crate) const MAX_ENTRIES: i64 = 10_000;
pub(crate) const DEFAULT_QUOTA_BYTES: i64 = 5 * 1024 * 1024;

/// Whose entries: one package, one user, one workspace (`None`: personal).
#[derive(Debug, Clone)]
pub(crate) struct StoreScope {
    pub(crate) pkg: String,
    pub(crate) user_id: String,
    pub(crate) workspace_id: Option<String>,
}

/// `StoreOutcome` refusal: status, code, message and the current version of a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) code: &'static str,
    pub(crate) error: String,
    pub(crate) current: Option<i64>,
}

fn fail(status: u16, code: &'static str, error: impl Into<String>) -> Refusal {
    Refusal {
        status,
        code,
        error: error.into(),
        current: None,
    }
}

fn not_found() -> Refusal {
    fail(404, "not_found", "No such key")
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-')
}

/// `storeKeyProblem`.
pub(crate) fn key_problem(key: &str) -> Option<&'static str> {
    if key.is_empty() || key.chars().count() > 200 || !key.chars().all(key_char) {
        return Some("A key is 1-200 letters, digits and . _ : / -");
    }
    key.split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
        .then_some("A key has no empty, \".\" or \"..\" segment between its slashes")
}

/// `storePrefixProblem` (`None` and empty list every key).
pub(crate) fn prefix_problem(prefix: Option<&str>) -> Option<&'static str> {
    match prefix {
        None | Some("") => None,
        Some(p) if p.chars().count() <= 200 && p.chars().all(key_char) => None,
        Some(_) => Some("A prefix is at most 200 letters, digits and . _ : / -"),
    }
}

/// `encodeStoreValue`: the JSON stored, or why it cannot be. `None` is `undefined`.
pub(crate) fn encode_value(value: Option<&Value>) -> Result<String, Refusal> {
    let Some(value) = value else {
        return Err(fail(400, "invalid_value", "The value is not JSON"));
    };
    let json = value.to_string();
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for ch in json.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '[' || ch == '{' {
            depth += 1;
            if depth > MAX_VALUE_DEPTH {
                return Err(fail(400, "invalid_value", "The value is too deeply nested"));
            }
        } else if ch == ']' || ch == '}' {
            depth = depth.saturating_sub(1);
        }
    }
    if json.contains("\\u0000") {
        return Err(fail(
            400,
            "invalid_value",
            "The value may not contain a NUL character",
        ));
    }
    if json.len() > MAX_VALUE_BYTES {
        return Err(too_large());
    }
    Ok(json)
}

fn too_large() -> Refusal {
    fail(
        413,
        "too_large",
        format!("A value is at most {MAX_VALUE_BYTES} bytes of JSON"),
    )
}

/// `pluginStoreQuota`.
pub(crate) fn quota_of_manifest(m: &Value) -> Option<i64> {
    let store = m
        .get("store")
        .filter(|s| !s.is_null() && *s != &Value::Bool(false))?;
    Some(
        store
            .get("quotaBytes")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_QUOTA_BYTES),
    )
}

/// `storeQuotaOf`: `None` when not installed or no store.
pub(crate) async fn quota_of(db: &PgPool, pkg: &str) -> Result<Option<i64>, Failure> {
    let m: Option<String> =
        sqlx::query_scalar("SELECT manifest::text FROM plugin_packages WHERE name = $1")
            .bind(pkg)
            .fetch_optional(db)
            .await?;
    Ok(m.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .as_ref()
        .and_then(quota_of_manifest))
}

const SCOPED: &str =
    "package_name = $1 AND user_id = $2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid";

/// `storeGet`: `{value, version, protectionLevel}`.
pub(crate) async fn get(
    db: &PgPool,
    s: &StoreScope,
    key: &str,
    max_protection: u8,
) -> Result<Result<(Value, i64, i16), Refusal>, Failure> {
    if let Some(p) = key_problem(key) {
        return Ok(Err(fail(400, "invalid_key", p)));
    }
    let row: Option<(String, i32, i16)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT value::text, version, protection_level FROM plugin_store WHERE {SCOPED} AND key = $4 LIMIT 1"
    )))
    .bind(&s.pkg)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some((v, version, level)) if level <= i16::from(max_protection) => Ok((
            serde_json::from_str(&v).map_err(|e| Failure::internal(e.to_string()))?,
            i64::from(version),
            level,
        )),
        _ => Err(not_found()),
    })
}

/// `storeList`: `{keys, truncated}` and the highest level handed over.
pub(crate) async fn list_keys(
    db: &PgPool,
    s: &StoreScope,
    prefix: Option<&str>,
    limit: Option<f64>,
    max_protection: u8,
) -> Result<Result<(Value, i16), Refusal>, Failure> {
    if let Some(p) = prefix_problem(prefix) {
        return Ok(Err(fail(400, "invalid_prefix", p)));
    }
    let limit = clamp_limit(limit);
    let like = prefix.filter(|p| !p.is_empty()).map(|p| {
        format!(
            "{}%",
            p.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        )
    });
    let rows: Vec<(String, i32, i32, i16, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT key, size_bytes, version, protection_level,
                to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
         FROM plugin_store WHERE {SCOPED} AND protection_level <= $4
           AND ($5::text IS NULL OR key LIKE $5)
         ORDER BY key LIMIT $6"
    )))
    .bind(&s.pkg)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(i16::from(max_protection))
    .bind(like)
    .bind(limit + 1)
    .fetch_all(db)
    .await?;
    let truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    let page: Vec<_> = rows
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(0))
        .collect();
    let level = page.iter().map(|r| r.3).max().unwrap_or(1).max(1);
    let keys: Vec<Value> = page
        .into_iter()
        .map(|(key, size, version, _, at)| {
            json!({ "key": key, "size": size, "version": version, "updatedAt": at })
        })
        .collect();
    Ok(Ok((json!({ "keys": keys, "truncated": truncated }), level)))
}

/// `Math.min(MAX_LIST, Math.max(1, Math.floor(limit ?? 100) || 100))`.
pub(crate) fn clamp_limit(limit: Option<f64>) -> i64 {
    let f = limit.unwrap_or(100.0).floor();
    #[allow(clippy::cast_possible_truncation)] // clamped below
    let n = if f.is_nan() || f == 0.0 {
        100
    } else {
        f.clamp(-1.0, 1e6) as i64
    };
    n.clamp(1, MAX_LIST)
}

/// `storePut` → `{version, size}` and the entry's previous level.
#[allow(clippy::too_many_lines)] // storePut and the repository's put, step by step
pub(crate) async fn put(
    db: &PgPool,
    s: &StoreScope,
    key: &str,
    value: Option<&Value>,
    if_version: Option<i64>,
    protection_level: u8,
    max_protection: u8,
) -> Result<Result<(i64, i64), Refusal>, Failure> {
    if let Some(p) = key_problem(key) {
        return Ok(Err(fail(400, "invalid_key", p)));
    }
    let Some(value) = value else {
        return Ok(Err(fail(
            400,
            "invalid_value",
            "The body is { value, ifVersion? }",
        )));
    };
    if if_version.is_some_and(|v| v < 0) {
        return Ok(Err(fail(
            400,
            "invalid_version",
            "ifVersion is a whole number, 0 for \"only if it does not exist\"",
        )));
    }
    let json = match encode_value(Some(value)) {
        Ok(j) => j,
        Err(r) => return Ok(Err(r)),
    };
    let Some(quota) = quota_of(db, &s.pkg).await? else {
        return Ok(Err(fail(403, "no_store", "This package declares no store")));
    };
    let call_level = i16::from(protection_level.clamp(1, 4));
    let mut tx = db.begin().await?;
    lock_user(&mut tx, &s.pkg, &s.user_id).await?;
    let current: Option<(i32, i32, i16)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT version, size_bytes, protection_level FROM plugin_store WHERE {SCOPED} AND key = $4 LIMIT 1"
    )))
    .bind(&s.pkg)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_some_and(|c| c.2 > i16::from(max_protection)) {
        return Ok(Err(not_found()));
    }
    let cur_version = current.map_or(0, |c| i64::from(c.0));
    if let Some(want) = if_version
        && cur_version != want
    {
        return Ok(Err(Refusal {
            current: Some(cur_version),
            ..fail(
                409,
                "version_conflict",
                format!("The entry is at version {cur_version}, not {want}"),
            )
        }));
    }
    let serialised: i32 = sqlx::query_scalar("SELECT octet_length(($1::jsonb)::text)::int")
        .bind(&json)
        .fetch_one(&mut *tx)
        .await?;
    if usize::try_from(serialised).unwrap_or(usize::MAX) > MAX_VALUE_BYTES {
        return Ok(Err(too_large()));
    }
    let size = ENTRY_OVERHEAD_BYTES + i64::try_from(key.len()).unwrap_or(0) + i64::from(serialised);
    let (bytes, entries): (i64, i64) = sqlx::query_as(
        "SELECT coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint
         FROM plugin_store_usage WHERE package_name = $1 AND user_id = $2::uuid",
    )
    .bind(&s.pkg)
    .bind(&s.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if current.is_none() && entries >= MAX_ENTRIES {
        return Ok(Err(fail(
            413,
            "too_many_entries",
            format!(
                "You keep at most {MAX_ENTRIES} entries in this package's store; delete some first"
            ),
        )));
    }
    let cur_size = current.map_or(0, |c| i64::from(c.1));
    if bytes - cur_size + size > quota && size > cur_size {
        return Ok(Err(fail(
            413,
            "quota",
            format!("This would take your data of this package over its quota of {quota} bytes"),
        )));
    }
    let level = call_level.max(current.map_or(1, |c| c.2));
    let version: i32 = if current.is_some() {
        let v = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "UPDATE plugin_store SET value = $5::jsonb, size_bytes = $6, protection_level = $7,
                    version = version + 1, updated_at = now()
             WHERE {SCOPED} AND key = $4 RETURNING version"
        )))
        .bind(&s.pkg)
        .bind(&s.user_id)
        .bind(&s.workspace_id)
        .bind(key)
        .bind(&json)
        .bind(i32::try_from(size).unwrap_or(i32::MAX))
        .bind(level)
        .fetch_one(&mut *tx)
        .await?;
        add_usage(&mut tx, s, size - cur_size, 0).await?;
        v
    } else {
        let v = sqlx::query_scalar(
            "INSERT INTO plugin_store (package_name, user_id, workspace_id, key, value, size_bytes, protection_level, version)
             VALUES ($1, $2::uuid, $3::uuid, $4, $5::jsonb, $6, $7, 1) RETURNING version",
        )
        .bind(&s.pkg)
        .bind(&s.user_id)
        .bind(&s.workspace_id)
        .bind(key)
        .bind(&json)
        .bind(i32::try_from(size).unwrap_or(i32::MAX))
        .bind(level)
        .fetch_one(&mut *tx)
        .await?;
        add_usage(&mut tx, s, size, 1).await?;
        v
    };
    tx.commit().await?;
    Ok(Ok((i64::from(version), size)))
}

/// `storeDelete` → `{deleted: true}`.
pub(crate) async fn delete_key(
    db: &PgPool,
    s: &StoreScope,
    key: &str,
    max_protection: u8,
) -> Result<Result<(), Refusal>, Failure> {
    if let Some(p) = key_problem(key) {
        return Ok(Err(fail(400, "invalid_key", p)));
    }
    let mut tx = db.begin().await?;
    lock_user(&mut tx, &s.pkg, &s.user_id).await?;
    let size: Option<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "DELETE FROM plugin_store WHERE {SCOPED} AND key = $4 AND protection_level <= $5 RETURNING size_bytes"
    )))
    .bind(&s.pkg)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(key)
    .bind(i16::from(max_protection))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(size) = size else {
        return Ok(Err(not_found()));
    };
    add_usage(&mut tx, s, -i64::from(size), -1).await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// `deleteUser`: one workspace (`Some(None)` personal), or all (`None`).
#[allow(clippy::option_option)] // Node's undefined (every workspace) / null (personal)
pub(crate) async fn delete_user(
    db: &PgPool,
    pkg: &str,
    user: &str,
    workspace: Option<Option<&str>>,
) -> Result<(i64, i64), Failure> {
    let mut tx = db.begin().await?;
    lock_user(&mut tx, pkg, user).await?;
    let (all, ws) = workspace.map_or((true, None), |w| (false, w));
    let ws_clause = "($3 OR workspace_id IS NOT DISTINCT FROM $4::uuid)";
    let sizes: Vec<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "DELETE FROM plugin_store WHERE package_name = $1 AND user_id = $2::uuid AND {ws_clause} RETURNING size_bytes"
    )))
    .bind(pkg)
    .bind(user)
    .bind(all)
    .bind(ws)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM plugin_store_usage WHERE package_name = $1 AND user_id = $2::uuid AND {ws_clause}"
    )))
    .bind(pkg)
    .bind(user)
    .bind(all)
    .bind(ws)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        i64::try_from(sizes.len()).unwrap_or(0),
        sizes.iter().map(|s| i64::from(*s)).sum(),
    ))
}

/// `usage`: bytes, entries and by user (largest first), of every user or one.
pub(crate) async fn usage(
    db: &PgPool,
    pkg: &str,
    user: Option<&str>,
) -> Result<(i64, i64, Vec<Value>), Failure> {
    let mut rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT user_id::text, coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint
         FROM plugin_store_usage
         WHERE package_name = $1 AND ($2::uuid IS NULL OR user_id = $2::uuid) AND entries > 0
         GROUP BY user_id",
    )
    .bind(pkg)
    .bind(user)
    .fetch_all(db)
    .await?;
    sort_by_bytes(&mut rows);
    let bytes = rows.iter().map(|r| r.1).sum();
    let entries = rows.iter().map(|r| r.2).sum();
    let by_user = rows
        .into_iter()
        .map(|(u, b, e)| json!({ "userId": u, "bytes": b, "entries": e }))
        .collect();
    Ok((bytes, entries, by_user))
}

/// `b.bytes - a.bytes || a.userId.localeCompare(b.userId)` (ids are uuids: ASCII).
pub(crate) fn sort_by_bytes(rows: &mut [(String, i64, i64)]) {
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

/// `usageOfUser`: package → (bytes, entries).
pub(crate) async fn usage_of_user(
    db: &PgPool,
    user: &str,
) -> Result<HashMap<String, (i64, i64)>, Failure> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT package_name, coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint
         FROM plugin_store_usage WHERE user_id = $1::uuid AND entries > 0 GROUP BY package_name",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(p, b, e)| (p, (b, e))).collect())
}

async fn lock_user(tx: &mut sqlx::PgConnection, pkg: &str, user: &str) -> Result<(), Failure> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("plugin-store:{pkg}:{user}"))
        .execute(tx)
        .await?;
    Ok(())
}

async fn add_usage(
    tx: &mut sqlx::PgConnection,
    s: &StoreScope,
    bytes: i64,
    entries: i64,
) -> Result<(), Failure> {
    if bytes == 0 && entries == 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO plugin_store_usage (package_name, user_id, workspace_id, bytes, entries)
         VALUES ($1, $2::uuid, $3::uuid, greatest(0, $4), greatest(0, $5)::int)
         ON CONFLICT (package_name, user_id, workspace_id) DO UPDATE
         SET bytes = greatest(0, plugin_store_usage.bytes + $4),
             entries = greatest(0, plugin_store_usage.entries + $5)::int",
    )
    .bind(&s.pkg)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(bytes)
    .bind(entries)
    .execute(tx)
    .await?;
    Ok(())
}

/// `storeWriteLimit`: one bucket per package and user for tools and pages.
pub(crate) fn write_limit(pkg: &str, user: &str) -> Result<(), i64> {
    limited(&format!("plugin-store-write:{pkg}:{user}"), 30.0, 5.0)
}

/// `readLevelOf`: the highest level `pkg` has read for `user` (1 when none).
pub(crate) async fn read_level_of(db: &PgPool, pkg: &str, user: &str) -> Result<u8, Failure> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1 LIMIT 1")
            .bind(format!("plugin-read-level:{pkg}:{user}"))
            .fetch_optional(db)
            .await?;
    Ok(raw.map_or(1, |r| {
        octipus_models::js::parse_int(&r)
            .filter(|n| n.fract() == 0.0 && (1.0..=4.0).contains(n))
            .map_or(4, |n| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 1..=4
                let l = n as u8;
                l
            })
    }))
}

// ── the page's routes ────────────────────────────────────────────────────

/// `STORE_AUDIT_WINDOW_MS`.
const AUDIT_WINDOW_MS: i64 = 60_000;
/// Kind → (requests counted since the last row, when the last row was written).
static AUDITED: LazyLock<Mutex<HashMap<String, (i64, i64)>>> = LazyLock::new(Mutex::default);

/// `storeAuditAggregator.count`: whether a row is due now, and for how many requests.
// ponytail: counts left at the end of a window are written by the kind's next
// request, not by Node's flush timer; add a timer if trailing counts matter.
fn audit_due(kind: &str, now: i64) -> Option<i64> {
    let mut map = AUDITED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(e) = map.get_mut(kind)
        && now - e.1 < AUDIT_WINDOW_MS
    {
        e.0 += 1;
        return None;
    }
    let count = 1 + map.get(kind).map_or(0, |e| e.0);
    if map.len() >= 5000 {
        map.clear();
    }
    map.insert(kind.to_owned(), (0, now));
    Some(count)
}

async fn audit_page_store(
    db: &PgPool,
    name: &str,
    user: &str,
    op: &str,
    status: u16,
    code: Option<&str>,
) {
    let kind = [name, user, op, &status.to_string(), code.unwrap_or("")].join("\n");
    let Some(count) = audit_due(&kind, chrono::Utc::now().timestamp_millis()) else {
        return;
    };
    let mut details = json!({ "op": op, "status": status });
    if let Some(c) = code {
        details["code"] = c.into();
    }
    details["count"] = count.into();
    details["windowMs"] = AUDIT_WINDOW_MS.into();
    details["aggregated"] = true.into();
    let action = if status < 400 {
        "tool_executed"
    } else {
        "permission_denied"
    };
    if let Err(err) = audit(db, user, action, "plugin_page", name, details).await {
        tracing::error!(
            ?err,
            plugin = name,
            op,
            "plugin page store: audit row could not be written"
        );
    }
}

fn refusal_reply(r: &Refusal) -> axum::response::Response {
    let mut body = json!({ "error": r.error, "code": r.code });
    if let Some(c) = r.current {
        body["current"] = c.into();
    }
    reply(
        StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        body,
    )
}

struct Gate {
    store: StoreScope,
    max_protection: u8,
    db: PgPool,
}

/// `pageStoreGate`.
async fn gate(
    state: &Arc<AppState>,
    p: &Principal,
    method: &Method,
    headers: &HeaderMap,
    name: &str,
    write: bool,
) -> Result<Result<Gate, axum::response::Response>, Failure> {
    if let Some(r) = user_denied(
        state,
        p,
        method,
        headers,
        if write { "api:write" } else { "api:read" },
    )
    .await?
    {
        return Ok(Err(r));
    }
    let user = user_id(p).to_owned();
    let refused = limited(&format!("plugin-page-store:{user}:{name}"), 60.0, 10.0)
        .and_then(|()| {
            if write {
                write_limit(name, &user)
            } else {
                Ok(())
            }
        })
        .err();
    if let Some(retry) = refused {
        return Ok(Err(with_header(
            reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "Too many store requests from this page; wait a moment", "code": "rate_limited" }),
            ),
            "retry-after",
            &retry.max(1).to_string(),
        )));
    }
    let rt = runtime(state).await?;
    let db = db(state)?;
    let row = find_row(&rt, name).await?;
    let row = match row {
        Some(r) if r.enabled && r.manifest.get("ui").is_some_and(|u| !u.is_null()) => r,
        _ => return Ok(Err(no_page())),
    };
    if run_problem(&rt, name).await.is_some() {
        return Ok(Err(no_page()));
    }
    if protection_approval(&db, name).await?.is_some() {
        return Ok(Err(reply(
            StatusCode::FORBIDDEN,
            json!({ "error": "Use the protected plugin view for this package.", "code": "protected_view_required" }),
        )));
    }
    let granted = granted_host_scopes(&row);
    let scope = if write { "store:write" } else { "store:read" };
    if !granted.iter().any(|s| s == scope) {
        return Ok(Err(reply(
            StatusCode::FORBIDDEN,
            json!({ "error": format!("{name} has no approved {scope} scope"), "code": "scope_missing" }),
        )));
    }
    let workspace_id = if is_shared(p) {
        workspace_id(p).map(str::to_owned)
    } else {
        None
    };
    Ok(Ok(Gate {
        store: StoreScope {
            pkg: name.to_owned(),
            user_id: user,
            workspace_id,
        },
        max_protection: effective_max_protection(&row.manifest, &granted),
        db,
    }))
}

fn no_page() -> axum::response::Response {
    reply(
        StatusCode::NOT_FOUND,
        json!({ "error": "No such plugin page", "code": "not_found" }),
    )
}

fn store_name(p: &Params) -> Result<&str, Failure> {
    let name = param(p, "name");
    if max_len(name, 50) {
        Ok(name)
    } else {
        Err(invalid("params"))
    }
}

fn key_of(uri: &Uri, name: &str) -> String {
    rest_after(uri.path(), &format!("/{name}/store/"))
}

/// `GET /api/plugins/{name}/store?prefix&limit`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(params): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = store_name(&params)?;
    let q = query_map(uri.query());
    if q.get("prefix").is_some_and(|v| !max_len(v, 200))
        || q.get("limit").is_some_and(|v| !max_len(v, 5))
    {
        return Err(invalid("query"));
    }
    let g = match gate(&state, &principal, &method, &headers, name, false).await? {
        Ok(g) => g,
        Err(r) => return Ok(r),
    };
    let limit = q
        .get("limit")
        .map(|l| octipus_models::js::parse_int(l).unwrap_or(f64::NAN));
    Ok(
        match list_keys(
            &g.db,
            &g.store,
            q.get("prefix").map(String::as_str),
            limit,
            g.max_protection,
        )
        .await?
        {
            Ok((v, _)) => ok(v),
            Err(r) => refusal_reply(&r),
        },
    )
}

/// `GET /api/plugins/{name}/store/{*}`: `{value, version}`.
pub(crate) async fn get_entry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(params): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = param(&params, "name");
    let g = match gate(&state, &principal, &method, &headers, name, false).await? {
        Ok(g) => g,
        Err(r) => return Ok(r),
    };
    Ok(
        match get(&g.db, &g.store, &key_of(&uri, name), g.max_protection).await? {
            Ok((value, version, _)) => ok(json!({ "value": value, "version": version })),
            Err(r) => refusal_reply(&r),
        },
    )
}

/// The PUT body: `{ value?: any, ifVersion?: integer >= 0 }`.
fn put_body(bytes: &[u8]) -> Result<(Option<Value>, Option<i64>), Failure> {
    let b: Map<String, Value> = body_object(bytes)?;
    let if_version = match b.get("ifVersion") {
        None => None,
        Some(v) => match v.as_f64() {
            Some(n) if n.fract() == 0.0 && n >= 0.0 => {
                #[allow(clippy::cast_possible_truncation)] // a version
                let n = n as i64;
                Some(n)
            }
            _ => return Err(invalid("body")),
        },
    };
    Ok((b.get("value").cloned(), if_version))
}

/// `PUT /api/plugins/{name}/store/{*}`: `{version}`.
pub(crate) async fn put_entry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(params): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    bytes: Bytes,
) -> Out {
    let (value, if_version) = put_body(&bytes)?;
    let name = param(&params, "name");
    let g = match gate(&state, &principal, &method, &headers, name, true).await? {
        Ok(g) => g,
        Err(r) => return Ok(r),
    };
    let level = g
        .max_protection
        .min(read_level_of(&g.db, name, &g.store.user_id).await?);
    let out = put(
        &g.db,
        &g.store,
        &key_of(&uri, name),
        value.as_ref(),
        if_version,
        level,
        g.max_protection,
    )
    .await?;
    let (status, code) = out
        .as_ref()
        .map_or_else(|r| (r.status, Some(r.code)), |_| (200, None));
    audit_page_store(&g.db, name, &g.store.user_id, "store.put", status, code).await;
    Ok(match out {
        Ok((version, _)) => ok(json!({ "version": version })),
        Err(r) => refusal_reply(&r),
    })
}

/// `DELETE /api/plugins/{name}/store/{*}`: `{deleted: true}`.
pub(crate) async fn delete_entry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(params): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = param(&params, "name");
    let g = match gate(&state, &principal, &method, &headers, name, true).await? {
        Ok(g) => g,
        Err(r) => return Ok(r),
    };
    let out = delete_key(&g.db, &g.store, &key_of(&uri, name), g.max_protection).await?;
    let (status, code) = out
        .as_ref()
        .map_or_else(|r| (r.status, Some(r.code)), |()| (200, None));
    audit_page_store(&g.db, name, &g.store.user_id, "store.delete", status, code).await;
    Ok(match out {
        Ok(()) => ok(json!({ "deleted": true })),
        Err(r) => refusal_reply(&r),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn keys_prefixes_and_limits() {
        assert_eq!(key_problem("a/b:c.d_e-f"), None);
        assert!(key_problem("").is_some());
        assert!(key_problem("a b").is_some());
        assert!(key_problem(&"a".repeat(201)).is_some());
        assert_eq!(key_problem(&"a".repeat(200)), None);
        for bad in ["a//b", "/a", "a/", "a/./b", "../a", "a/.."] {
            assert_eq!(
                key_problem(bad),
                Some("A key has no empty, \".\" or \"..\" segment between its slashes"),
                "{bad}"
            );
        }
        assert_eq!(key_problem("a..b"), None);
        assert_eq!(prefix_problem(None), None);
        assert_eq!(prefix_problem(Some("")), None);
        assert_eq!(prefix_problem(Some("x/")), None);
        assert!(prefix_problem(Some("x%")).is_some());
        assert_eq!(clamp_limit(None), 100);
        assert_eq!(clamp_limit(Some(f64::NAN)), 100);
        assert_eq!(clamp_limit(Some(0.0)), 100);
        assert_eq!(clamp_limit(Some(-5.0)), 1);
        assert_eq!(clamp_limit(Some(2.7)), 2);
        assert_eq!(clamp_limit(Some(99999.0)), 1000);
    }

    #[test]
    fn values_and_quota() {
        assert_eq!(
            encode_value(Some(&json!({"a": [1, "]"]}))).unwrap(),
            r#"{"a":[1,"]"]}"#
        );
        assert_eq!(
            encode_value(None).unwrap_err().error,
            "The value is not JSON"
        );
        let mut deep = json!(1);
        for _ in 0..128 {
            deep = json!([deep]);
        }
        assert!(encode_value(Some(&deep)).is_ok());
        let deeper = json!([deep]);
        assert_eq!(
            encode_value(Some(&deeper)).unwrap_err().error,
            "The value is too deeply nested"
        );
        // Brackets inside strings, escaped quotes included, are not containers.
        let s = json!({"s": "\\\"[[[[".repeat(200)});
        assert!(encode_value(Some(&s)).is_ok());
        assert_eq!(
            encode_value(Some(&json!("a\u{0}b"))).unwrap_err().code,
            "invalid_value"
        );
        let big = json!("x".repeat(MAX_VALUE_BYTES));
        let r = encode_value(Some(&big)).unwrap_err();
        assert_eq!((r.status, r.code), (413, "too_large"));
        assert_eq!(quota_of_manifest(&json!({})), None);
        assert_eq!(
            quota_of_manifest(&json!({"store": {}})),
            Some(DEFAULT_QUOTA_BYTES)
        );
        assert_eq!(
            quota_of_manifest(&json!({"store": {"quotaBytes": 2048}})),
            Some(2048)
        );
    }

    #[test]
    fn put_bodies() {
        assert_eq!(put_body(br#"{"value":1}"#).unwrap(), (Some(json!(1)), None));
        assert_eq!(
            put_body(br#"{"value":null,"ifVersion":0}"#).unwrap(),
            (Some(Value::Null), Some(0))
        );
        assert_eq!(put_body(b"{}").unwrap(), (None, None));
        for bad in [
            &b""[..],
            b"[]",
            br#"{"ifVersion":-1}"#,
            br#"{"ifVersion":1.5}"#,
            br#"{"ifVersion":"1"}"#,
        ] {
            assert!(put_body(bad).is_err());
        }
    }

    #[test]
    fn audit_windows() {
        let k = "test-kind-aggregate";
        assert_eq!(audit_due(k, 1_000), Some(1));
        assert_eq!(audit_due(k, 2_000), None);
        assert_eq!(audit_due(k, 3_000), None);
        assert_eq!(audit_due(k, 61_000), Some(3));
        assert_eq!(audit_due(k, 121_000), Some(1));
    }

    #[test]
    fn usage_sorting() {
        let mut rows = vec![
            ("b".to_owned(), 10, 1),
            ("a".to_owned(), 10, 2),
            ("c".to_owned(), 99, 1),
        ];
        sort_by_bytes(&mut rows);
        let ids: Vec<_> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(ids, ["c", "a", "b"]);
    }
}
