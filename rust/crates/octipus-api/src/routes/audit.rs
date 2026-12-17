//! `GET /api/admin/audit` (src/api/routes/admin.ts, the audit log) over
//! `AuditRepository.findByUser` / `findByAction` / `listRecent`
//! (src/db/repositories/audit-repository.ts). The rest of the `admin` tag
//! stays with Node.
//!
//! A negative `limit` drops the `LIMIT` (Drizzle omits one that is not
//! `>= 0`). An `action` that is not an `audit_action` label and a decoded
//! NUL fail in Postgres: Node's uncaught 500 `Internal server error`.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use serde_json::json;
use sqlx::AssertSqlSafe;

use super::notes::rows;
use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

/// One `audit_log` row as Drizzle returns it (schema field order,
/// `createdAt` as `Date.toISOString`, `inet` in its output form).
const ROW_JSON: &str = r#"json_build_object(
    'id', a.id, 'userId', a.user_id, 'action', a.action, 'resourceType', a.resource_type,
    'resourceId', a.resource_id, 'details', a.details, 'ipAddress', a.ip_address,
    'userAgent', a.user_agent, 'channelType', a.channel_type, 'sessionId', a.session_id,
    'workspaceId', a.workspace_id,
    'createdAt', to_char(a.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `Math.min(parseInt(query.limit || '100', 10) || 100, 1000)`; negative
/// stays negative (no `LIMIT`).
fn limit(raw: Option<&String>) -> f64 {
    raw.filter(|v| !v.is_empty())
        .and_then(|v| js_parse_int(v))
        .filter(|n| *n != 0.0)
        .unwrap_or(100.0)
        .min(1000.0)
}

/// `GET /api/admin/audit?limit&userId&action`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&principal) {
        return Ok(Reply::status(status, body));
    }
    let db = state.db()?;
    let q = query_map(raw.as_deref());
    // Negative: no `LIMIT` (NULL); else the cast is exact for 1..=1000.
    #[allow(clippy::cast_possible_truncation)]
    let limit = Some(limit(q.get("limit")))
        .filter(|l| *l >= 0.0)
        .map(|l| l as i64);
    let user = q.get("userId").filter(|u| !u.is_empty());
    let action = q.get("action").filter(|a| !a.is_empty());
    let (filter, value) = match (user, action) {
        (Some(u), _) => ("WHERE a.user_id = $1", Some(u)),
        (None, Some(a)) => ("WHERE a.action = $1::audit_action", Some(a)),
        (None, None) => ("WHERE $1::text IS NULL", None),
    };
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM audit_log a {filter} ORDER BY a.created_at DESC LIMIT $2"
    )))
    .bind(value)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(json!({ "entries": rows(&texts)? })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_follows_parse_int_with_default_and_cap() {
        let l = |v: &str| limit(Some(&v.to_owned()));
        assert!((limit(None) - 100.0).abs() < f64::EPSILON);
        for (raw, want) in [
            ("", 100.0),
            ("0", 100.0),
            ("-0", 100.0),
            ("abc", 100.0),
            ("3", 3.0),
            ("2.9", 2.0),
            (" 7", 7.0),
            ("1e3", 1.0),
            ("5000", 1000.0),
            ("-1", -1.0),
        ] {
            assert!((l(raw) - want).abs() < f64::EPSILON, "{raw}");
        }
    }

    #[test]
    fn limit_handles_cap_boundaries_and_javascript_numeric_prefixes() {
        for (raw, want) in [
            ("999", 999.0),
            ("1000", 1000.0),
            ("1001", 1000.0),
            ("+001", 1.0),
            ("0x10", 100.0),
            ("-0x10", 100.0),
            ("-0.9", 100.0),
            (".9", 100.0),
            ("Infinity", 100.0),
            ("\u{feff}7rest", 7.0),
        ] {
            assert!(
                (limit(Some(&raw.to_owned())) - want).abs() < f64::EPSILON,
                "{raw:?}"
            );
        }
        assert!((limit(Some(&"9".repeat(400))) - 1000.0).abs() < f64::EPSILON);
        // A huge negative stays negative: no `LIMIT`.
        assert!(limit(Some(&format!("-{}", "9".repeat(400)))) < 0.0);
    }
}
