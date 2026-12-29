//! Audit shadow (src/api/middleware/audit-shadow.ts): one `audit_log` row
//! with action `api_request` for every state-changing `/api/` request a
//! native route answers. Never blocks or fails the request.

use axum::http::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::auth::Principal;

const SKIP_PREFIXES: &[&str] = &[
    "/api/health",
    "/api/webhooks/",
    "/api/hooks/incoming/",
    "/api/voice/webhook/",
    "/api/channels/whatsapp/webhook",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/auth/register",
];

/// `shouldAudit`.
#[must_use]
pub fn should_audit(method: &Method, path: &str) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && path.starts_with("/api/")
        && !SKIP_PREFIXES.iter().any(|p| path.starts_with(p))
}

/// `auditedPath`: a space invite, calendar feed or guest link token never lands
/// in the log.
#[must_use]
pub fn audited_path(path: &str) -> String {
    if path.starts_with("/api/feeds/calendar/") || path.starts_with("/api/guest/") {
        return octipus_core::telemetry::redact_path(path);
    }
    match path.strip_prefix("/api/invites/") {
        Some(rest) if !rest.is_empty() && !rest.starts_with('/') => {
            let tail = rest.find('/').map_or("", |i| &rest[i..]);
            format!("/api/invites/[token]{tail}")
        }
        _ => path.to_owned(),
    }
}

/// `resourceTypeFromPath`: the first segment after `/api/`.
#[must_use]
pub fn resource_type(path: &str) -> Option<String> {
    let seg = path.strip_prefix("/api/")?.split(['/', '?']).next()?;
    (!seg.is_empty()).then(|| seg.to_owned())
}

/// One request's audit record.
pub(crate) struct Entry {
    pub principal: Principal,
    pub method: Method,
    pub path: String,
    /// `ctx.set.status ?? 200`: the status a hook or handler set explicitly.
    pub status: u16,
    pub duration_ms: u128,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

/// `writeApiAudit`'s base details object.
#[must_use]
pub(crate) fn details(e: &Entry) -> Value {
    json!({
        "method": e.method.as_str(),
        "path": audited_path(&e.path),
        "status": e.status,
        "duration": e.duration_ms,
        "principalKind": if e.principal.is_authenticated() { "user" } else { "anonymous" },
    })
}

/// Insert the row in the background, as Node does (`void writeApiAudit`).
pub(crate) fn record(db: &PgPool, e: Entry) {
    let db = db.clone();
    tokio::spawn(async move {
        let user = e.principal.user.as_ref();
        let result = sqlx::query(
            "WITH request AS (
                SELECT $5::jsonb || CASE WHEN $6::text IS NULL THEN '{}'::jsonb
                    ELSE jsonb_build_object('impersonate', jsonb_build_object(
                        'actorUserId', $6::text,
                        'actorUsername', (SELECT username FROM users WHERE id = $6::uuid),
                        'targetUserId', $1::text,
                        'targetUsername', $7::text)) END AS details
             )
             INSERT INTO audit_log (user_id, action, resource_type, ip_address, user_agent, details)
             SELECT $1, 'api_request'::audit_action, $2, $3::inet, $4, details FROM request
             UNION ALL
             SELECT $6, 'api_request'::audit_action, $2, $3::inet, $4,
                    details || '{\"mirroredFromTarget\":true}'::jsonb
             FROM request WHERE $6 IS NOT NULL AND $6 <> $1",
        )
        .bind(user.map(|u| u.id.as_str()))
        .bind(resource_type(&e.path))
        .bind(e.ip.as_deref())
        .bind(e.user_agent.as_deref())
        .bind(details(&e).to_string())
        .bind(user.and_then(|u| u.actor_user_id.as_deref()))
        .bind(user.map(|u| u.username.as_str()))
        .execute(&db)
        .await;
        if let Err(err) = result {
            tracing::warn!(%err, "audit-shadow: failed to record api_request");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_state_changing_api_requests_outside_the_skip_list() {
        assert!(should_audit(&Method::POST, "/api/notifications/read-all"));
        assert!(should_audit(&Method::DELETE, "/api/x"));
        assert!(!should_audit(&Method::GET, "/api/notifications"));
        assert!(!should_audit(&Method::OPTIONS, "/api/notifications"));
        assert!(!should_audit(&Method::POST, "/api/health/x"));
        assert!(!should_audit(&Method::POST, "/api/auth/login"));
        assert!(!should_audit(&Method::POST, "/v1/chat/completions"));
        assert!(should_audit(&Method::POST, "/api/auth/api-tokens"));
    }

    #[test]
    fn invite_tokens_are_masked_and_resource_is_the_first_segment() {
        assert_eq!(
            audited_path("/api/feeds/calendar/secret.ics"),
            "/api/feeds/calendar/[REDACTED]"
        );
        assert_eq!(
            audited_path("/api/invites/secret/accept"),
            "/api/invites/[token]/accept"
        );
        assert_eq!(audited_path("/api/invites/secret"), "/api/invites/[token]");
        // A tab opened on 0.9.0 still asks with the token in the path.
        assert_eq!(audited_path("/api/guest/secret"), "/api/guest/[REDACTED]");
        assert_eq!(audited_path("/api/guest/session"), "/api/guest/session");
        assert_eq!(
            audited_path("/api/notifications/x/read"),
            "/api/notifications/x/read"
        );
        assert_eq!(
            resource_type("/api/notifications/x").as_deref(),
            Some("notifications")
        );
        assert_eq!(resource_type("/api/").as_deref(), None);
    }

    #[test]
    fn details_carry_status_duration_and_principal_kind() {
        let e = Entry {
            principal: Principal::ANONYMOUS,
            method: Method::POST,
            path: "/api/notifications/read-all".into(),
            status: 401,
            duration_ms: 3,
            ip: None,
            user_agent: None,
        };
        assert_eq!(
            details(&e),
            json!({"method": "POST", "path": "/api/notifications/read-all", "status": 401, "duration": 3, "principalKind": "anonymous"})
        );
    }
}
