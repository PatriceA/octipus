//! Tool permission requests and root-agent approvals over REST:
//! src/api/routes/permission-requests.ts (the requester's own view) and
//! src/api/routes/admin-approvals.ts (an admin answering for someone else).
//!
//! Since the gateway cutover (c9764a53) the agents and their waiters run in
//! this process, so an answer goes through the gateway dispatcher's
//! [`PermissionManager`]: it wakes the waiting agent and publishes
//! `permission.resolved`.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_agent::permissions::{PermissionManager, SettleError};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{body_object, utf16_len};
use super::spaces::iso;
use crate::AppState;
use crate::approvals::{Audience, Decision, Responder, admin_visible};
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{ClientAddr, Failure, Principal, Reply};

const NOT_FOUND: &str = "Permission request not found or already resolved";
use crate::approvals::NOT_FOUND as APPROVAL_NOT_FOUND;

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

/// The process's manager (`getPermissionManager()`), or one over the pool
/// when no gateway runs (then no agent waits here).
fn manager(state: &AppState) -> Result<Arc<PermissionManager>, Failure> {
    Ok(match state.gateway_handler() {
        Some(d) => Arc::clone(d.permissions()),
        None => PermissionManager::new(state.db()?.clone()),
    })
}

fn user_id(principal: &Principal) -> Option<&str> {
    principal.user.as_ref().map(|u| u.id.as_str())
}

fn denied(principal: &Principal) -> Option<Reply> {
    admin_denied(principal).map(|(status, body)| Reply::status(status, body))
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn boolean(b: &Map<String, Value>, key: &str) -> Result<bool, Failure> {
    b.get(key).and_then(Value::as_bool).ok_or_else(invalid)
}

/// An optional `t.String({ maxLength })`.
fn opt_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if utf16_len(s) <= max => Ok(Some(s)),
        Some(_) => Err(invalid()),
    }
}

/// `reason: t.String({ minLength: 1, maxLength: 1000 })`.
fn reason(b: &Map<String, Value>) -> Result<&str, Failure> {
    match b.get("reason") {
        Some(Value::String(s)) if (1..=1000).contains(&utf16_len(s)) => Ok(s),
        _ => Err(invalid()),
    }
}

// ── The requester's own view ─────────────────────────────────────────────

/// `GET /api/permission-requests/pending`.
pub(crate) async fn pending(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    Ok(Reply::ok(manager(&state)?.pending_view(user).await?))
}

/// A question approved without its answers stays pending: 400 with why
/// (`ApprovalNeedsAnswersError`); anything else is a 500.
fn settled<T>(r: Result<T, SettleError>) -> Result<Result<T, Reply>, Failure> {
    match r {
        Ok(v) => Ok(Ok(v)),
        Err(SettleError::NeedsAnswers(m)) => Ok(Err(error(StatusCode::BAD_REQUEST, &m))),
        Err(SettleError::Db(e)) => Err(e.into()),
    }
}

/// `POST /api/permission-requests/{id}/respond`.
pub(crate) async fn respond(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let approved = boolean(&b, "approved")?;
    let resolution = opt_string(&b, "resolution", usize::MAX)?;
    let Some(user) = user_id(&principal) else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let view = manager(&state)?
        .respond_view(&id, user, approved, resolution)
        .await;
    Ok(settled(view)?.map_or_else(|r| r, Reply::ok))
}

// ── An admin answering for someone else ──────────────────────────────────

/// `adminMayAnswer`: never a request of a space or a room (D9).
const ADMIN_MAY_ANSWER: &str = "NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.kind = 'shared'
   AND w.id = COALESCE(p.workspace_id, (SELECT s.workspace_id FROM sessions s WHERE s.id = p.session_id)))";

/// `GET /api/admin/permission-requests`: `getAllPendingRequests(forAdmin)`.
pub(crate) async fn admin_pending(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('requestId', p.id, 'userId', p.user_id, 'agentId', p.agent_id,
             'sessionId', p.session_id, 'toolId', p.skill_id, 'action', p.action,
             'toolName', COALESCE(p.context->'toolName', to_jsonb(p.action)),
             'createdAt', {})::text
         FROM permission_requests p
         WHERE p.status = 'pending' AND (p.expires_at IS NULL OR p.expires_at > NOW())
           AND {ADMIN_MAY_ANSWER}",
        iso("p.created_at")
    )))
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(
        json!({ "requests": super::notes::rows(&texts)? }),
    ))
}

/// `(requester, session, tool id, action)` of a request: the columns the
/// admin's audit row names, which never change once a request is raised.
async fn request_row(
    db: &PgPool,
    id: &str,
) -> Result<Option<(String, Option<String>, String, String)>, Failure> {
    Ok(sqlx::query_as(
        "SELECT user_id::text, session_id::text, skill_id, action FROM permission_requests WHERE id::text = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// `POST /api/admin/permission-requests/{id}/resolve`.
pub(crate) async fn admin_resolve(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Extension(addr): Extension<ClientAddr>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let approved = boolean(&b, "approved")?;
    let reason = reason(&b)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let admin = user_id(&principal).unwrap_or_default();
    let db = state.db()?;
    let row = request_row(db, &id).await?;
    let resolved = if row.is_some() {
        let r = manager(&state)?
            .resolve_as_admin(&id, approved, admin, reason)
            .await;
        match settled(r)? {
            Ok(r) => r,
            Err(reply) => return Ok(reply),
        }
    } else {
        false
    };
    let (Some((requester, session, tool_id, action)), true) = (row, resolved) else {
        return Ok(error(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details, ip_address)
         VALUES ($1, $2::audit_action, 'permission', $3, $4::uuid, $5::jsonb, $6::inet)",
    )
    .bind(admin)
    .bind(if approved {
        "permission_granted"
    } else {
        "permission_denied"
    })
    .bind(&id)
    .bind(session.as_deref().filter(|s| !s.is_empty()))
    .bind(
        json!({
            "adminResolution": true,
            "requesterUserId": requester,
            "toolId": tool_id,
            "action": action,
            "reason": reason,
        })
        .to_string(),
    )
    .bind(addr.0.as_deref())
    .execute(db)
    .await?;
    Ok(Reply::ok(json!({
        "resolved": true,
        "status": if approved { "approved" } else { "denied" },
        "requesterUserId": requester,
    })))
}

/// `GET /api/admin/approvals`: live approvals the install administrator can answer.
pub(crate) async fn approvals(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let mut visible = Vec::new();
    for prompt in state.approvals.pending(None) {
        if admin_visible(db, &prompt.session).await? {
            visible.push(prompt.public(Audience::Admin));
        }
    }
    Ok(Reply::ok(json!({"approvals":visible})))
}

/// `POST /api/admin/approvals/{id}/resolve`: resolve another user's request with an audit reason.
pub(crate) async fn approval_resolve(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    addr: Option<Extension<ClientAddr>>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let approved = boolean(&b, "approved")?;
    let reason = reason(&b)?;
    let response = opt_string(&b, "response", 4000)?;
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let Some(actor) = user_id(&principal) else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let ip = addr.as_ref().and_then(|a| a.0.0.as_deref());
    let resolved = state
        .approvals
        .decide(
            &state,
            &id,
            Responder::Admin { actor, reason, ip },
            approved,
            response,
        )
        .await?;
    Ok(match resolved {
        Decision::Resolved(prompt) => {
            Reply::ok(json!({"resolved":true,"requesterUserId":prompt.user}))
        }
        Decision::Missing => error(StatusCode::NOT_FOUND, APPROVAL_NOT_FOUND),
        Decision::Settled => error(StatusCode::CONFLICT, APPROVAL_NOT_FOUND),
        Decision::Expired(msg) => error(StatusCode::CONFLICT, &msg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_is_required_and_bounded() {
        let ok = json!({"reason": "x"});
        assert!(reason(ok.as_object().expect("object")).is_ok());
        for bad in [json!({}), json!({"reason": ""}), json!({"reason": 1})] {
            assert!(reason(bad.as_object().expect("object")).is_err());
        }
        let long = json!({"reason": "x".repeat(1001)});
        assert!(reason(long.as_object().expect("object")).is_err());
    }

    /// `maxLength` counts UTF-16 units: 500 emoji are 1000 units (accepted),
    /// one more `x` makes 1001 (rejected).
    #[test]
    fn reason_bounds_count_utf16_units() {
        let emoji = "😀".repeat(500);
        let ok = json!({ "reason": emoji });
        assert_eq!(
            reason(ok.as_object().expect("object")).ok(),
            Some(emoji.as_str())
        );
        let bad = json!({ "reason": format!("{emoji}x") });
        assert!(reason(bad.as_object().expect("object")).is_err());
    }

    /// `response: t.Optional(t.String({ maxLength: 4000 }))`: omitted is fine,
    /// `null` is not a string.
    #[test]
    fn opt_string_omitted_null_and_bounds() {
        let get = |v: Value| {
            opt_string(v.as_object().expect("object"), "response", 4000).map(|s| s.map(str::len))
        };
        assert_eq!(get(json!({})).ok(), Some(None));
        assert!(get(json!({ "response": null })).is_err());
        assert_eq!(
            get(json!({ "response": "x".repeat(4000) })).ok(),
            Some(Some(4000))
        );
        assert!(get(json!({ "response": "x".repeat(4001) })).is_err());
    }

    /// `approved: t.Boolean()` takes no coercion: `false` passes, a missing
    /// key, `"false"` or `0` do not.
    #[test]
    fn approved_is_a_strict_boolean() {
        let ok = json!({ "approved": false });
        assert_eq!(
            boolean(ok.as_object().expect("object"), "approved").ok(),
            Some(false)
        );
        for bad in [
            json!({}),
            json!({ "approved": "false" }),
            json!({ "approved": 0 }),
        ] {
            assert!(boolean(bad.as_object().expect("object"), "approved").is_err());
        }
    }

    /// The real `approval_resolve` behind an axum router: an admin answering a
    /// non-UUID id gets Node's 404 without a query; a malformed body gets 422.
    /// The pool is lazy and unreachable, so any DB access would fail the test.
    #[tokio::test]
    #[allow(clippy::unwrap_used)] // test: a panic fails it
    async fn approval_resolve_over_http() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::post;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        use crate::pipeline::{Credential, Native, User};

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://x@127.0.0.1:1/x")
            .unwrap();
        let state = Arc::new(
            AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
                .unwrap()
                .with_native(Native::new(pool, octipus_core::config::Env::new())),
        );
        let admin = Principal {
            user: Some(User {
                id: "00000000-0000-0000-0000-000000000001".into(),
                username: "admin".into(),
                is_admin: true,
                scopes: vec![],
                credential: Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: None,
        };
        let app = Router::new()
            .route("/api/admin/approvals/{id}/resolve", post(approval_resolve))
            .layer(Extension(admin))
            .with_state(state);
        let call = |body: &'static str| {
            let app = app.clone();
            async move {
                let res = app
                    .oneshot(
                        Request::post("/api/admin/approvals/not-a-uuid/resolve")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let bytes = res.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let valid = r#"{"approved":true,"reason":"ok"}"#;
        assert_eq!(
            call(valid).await,
            (
                StatusCode::NOT_FOUND,
                json!({ "error": APPROVAL_NOT_FOUND })
            )
        );
        let invalid = (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "Invalid request data" }),
        );
        for bad in [
            "{",
            "[]",
            r#"{"approved":"true","reason":"ok"}"#,
            r#"{"approved":true}"#,
            r#"{"approved":true,"reason":"ok","response":null}"#,
        ] {
            assert_eq!(call(bad).await, invalid, "{bad}");
        }

        // ponytail: timing is printed, not asserted (no threshold on shared CI).
        let n = 200;
        let start = std::time::Instant::now();
        for _ in 0..n {
            assert_eq!(call(valid).await.0, StatusCode::NOT_FOUND);
        }
        let elapsed = start.elapsed();
        eprintln!(
            "approval_resolve: {n} requests in {elapsed:?} ({:?}/request)",
            elapsed / n
        );
    }
}
