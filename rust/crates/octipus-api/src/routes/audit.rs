//! `GET /api/admin/audit` (src/api/routes/admin.ts, the audit log) over
//! `AuditRepository.findByUser` / `findByAction` / `listRecent`
//! (src/db/repositories/audit-repository.ts). The rest of the `admin` tag
//! stays with Node.
//!
//! Node keeps a negative `limit` (Drizzle binds it as is, the database answers
//! every row, and a huge one overflows `bigint` in Node's own error) and the
//! requests whose answer is a database error it words itself: an `action`
//! that is not an `audit_action` label (enum input error) and a decoded NUL
//! (text parameter error). Escaped paths, bad query escapes and repeated
//! keys go to Node too, as in the other groups.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};
use tokio::sync::OnceCell;

use super::notes::{escapes_ok, rows};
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
/// stays negative (Node's, see the module comment).
fn limit(raw: Option<&String>) -> f64 {
    raw.filter(|v| !v.is_empty())
        .and_then(|v| js_parse_int(v))
        .filter(|n| *n != 0.0)
        .unwrap_or(100.0)
        .min(1000.0)
}

/// The request-shape half of [`to_node`].
fn shape_to_node(rest: &str, query: Option<&str>) -> bool {
    if rest.contains('%') {
        return true;
    }
    let Some(q) = query else { return false };
    if !escapes_ok(q) {
        return true;
    }
    let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
    let mut seen = HashSet::new();
    pairs
        .iter()
        .any(|(k, v)| !seen.insert(k.as_str()) || k.contains('\0') || v.contains('\0'))
        || limit(query_map(Some(q)).get("limit")) < 0.0
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline. An unknown database answer hands over too.
pub(crate) async fn to_node(db: &PgPool, rest: &str, query: Option<&str>) -> bool {
    if shape_to_node(rest, query) {
        return true;
    }
    let q = query_map(query);
    // `userId` wins over `action` (the route's if/else).
    if q.get("userId").is_some_and(|u| !u.is_empty()) {
        return false;
    }
    let Some(action) = q.get("action").filter(|a| !a.is_empty()) else {
        return false;
    };
    labels(db).await.is_none_or(|known| !known.contains(action))
}

/// The `audit_action` labels, read once per process: the routing decision
/// runs before authentication and rate limiting, so a per-request lookup
/// would let anonymous callers drive database load. A failed read is not
/// cached (that request goes to Node, the next one retries).
// ponytail: labels added by a later migration while this process runs stay
// unknown here, so those requests go to Node (correct, one hop slower);
// Postgres cannot drop enum labels, so the cache never wrongly says known.
async fn labels(db: &PgPool) -> Option<&'static HashSet<String>> {
    static LABELS: OnceCell<HashSet<String>> = OnceCell::const_new();
    LABELS
        .get_or_try_init(|| async {
            sqlx::query_scalar::<_, String>("SELECT unnest(enum_range(NULL::audit_action))::text")
                .fetch_all(db)
                .await
                .map(|v| v.into_iter().collect())
        })
        .await
        .ok()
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
    // Negative limits are Node's (`to_node`); the cast is exact for 1..=1000.
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit(q.get("limit")) as i64;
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
    fn odd_shapes_go_to_node() {
        assert!(!shape_to_node("", None));
        assert!(!shape_to_node("", Some("limit=3&userId=x&action=login")));
        assert!(shape_to_node("%2F", None));
        assert!(shape_to_node("", Some("limit=%zz")));
        assert!(shape_to_node("", Some("limit=1&limit=2")));
        assert!(shape_to_node("", Some("userId=%00")));
        assert!(shape_to_node("", Some("%00=x")));
        assert!(shape_to_node("", Some("limit=-1")));
        assert!(!shape_to_node("", Some("limit=-0")));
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
        assert!(shape_to_node(
            "",
            Some(&format!("limit=-{}", "9".repeat(400)))
        ));
    }

    #[test]
    fn shape_checks_decoded_keys_without_double_decoding_values() {
        for query in [
            "limit=1&%6cimit=2",
            "unused=x&unused=y",
            "unused=%00",
            "limit=%",
            "limit=%2",
            "limit=-1suffix",
        ] {
            assert!(shape_to_node("", Some(query)), "{query}");
        }
        for query in [
            "limit=-0.9",
            "limit=-0x10",
            "limit=%2B001",
            "userId=%2500",
            "unused=%2525",
            "limit=1&userId=1",
        ] {
            assert!(!shape_to_node("", Some(query)), "{query}");
        }
    }
}
