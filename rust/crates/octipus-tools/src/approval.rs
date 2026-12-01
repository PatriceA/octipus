//! The approval prompt of an attended ASK: `PermissionManager.requestApproval`,
//! `waitForApproval` and `cancelWaits` (src/security/permissions.ts).
//!
//! The `permission_requests` row is the hand-off. Whoever answers (Node's
//! permission routes and WS `permission.respond` while they stay Node's)
//! settles the row; the waiter here reads it back, so an answer given in
//! another process resumes the call.
//!
//! Not here (WS gateway, plan item 3j): the `permission.request` WS event,
//! the phone push and the wait-state events; until then a prompt raised here
//! is seen through the pending list (`GET /api/permission-requests`), which
//! reads the row. Flow labels live in Node's memory, so `flowConsent` is the
//! empty label of a session this process has not observed.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::middleware::{Caller, DispatchError, audit};

// ponytail: the waiter polls the row. Node settles its waiter in memory;
// switch to LISTEN/NOTIFY when the WS gateway (and the answer routes) are
// native and can notify.
const POLL: Duration = Duration::from_millis(200);

/// `requestApproval`: write the pending row and the `permission_requested`
/// audit row; the id to [`wait`] on.
///
/// # Errors
/// The row cannot be written (the audit row is best effort, as in Node).
pub async fn request(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    action: &str,
    args: &Value,
    tool_name: &str,
) -> Result<String, DispatchError> {
    let session = Some(caller.session_id.as_str()).filter(|s| !s.is_empty());
    let context = json!({
        "toolName": if tool_name.is_empty() { action } else { tool_name },
        "toolArguments": args,
        "flowConsent": { "secret": false, "private": false, "suspicious": false },
    });
    let id: String = sqlx::query_scalar(
        "INSERT INTO permission_requests (user_id, agent_id, session_id, workspace_id, skill_id, action, context)
         VALUES ($1::uuid, $2, $3::uuid, $4::uuid, $5, $6, $7::jsonb) RETURNING id::text",
    )
    .bind(&caller.user_id)
    .bind(&caller.agent_id)
    .bind(session)
    .bind(caller.workspace_id.as_deref())
    .bind(tool_id)
    .bind(action)
    .bind(context.to_string())
    .fetch_one(db)
    .await
    .map_err(|e| DispatchError::Failed(e.to_string()))?;
    if let Err(err) = audit(
        db,
        &caller.user_id,
        "permission_requested",
        "permission",
        &id,
        session,
        &json!({ "toolId": tool_id, "action": action, "agentId": caller.agent_id }),
    )
    .await
    {
        tracing::error!(%err, request_id = id, "Approval request saved but audit logging failed");
    }
    tracing::info!(
        request_id = id,
        user_id = caller.user_id,
        tool_id,
        action,
        "Permission requested"
    );
    Ok(id)
}

/// `waitForApproval` without a deadline: `true` once the row is approved,
/// `false` once it is denied or expired (also by [`cancel_waits`] or Node's
/// boot sweep). A read failure is retried: Node's waiter does not fail either.
pub async fn wait(db: &PgPool, request_id: &str) -> bool {
    loop {
        let status: Result<Option<String>, _> =
            sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
                .bind(request_id)
                .fetch_optional(db)
                .await;
        match status {
            Ok(Some(s)) if s == "approved" => return true,
            Ok(Some(s)) if s == "pending" => {}
            Ok(_) => return false,
            Err(err) => {
                tracing::warn!(%err, request_id, "Could not read approval request; retrying");
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

/// `cancelWaits`: expire every pending request of `agent_id`, which releases
/// its waiters as unapproved. Returns how many rows were expired.
///
/// # Errors
/// A database failure.
pub async fn cancel_waits(db: &PgPool, agent_id: &str) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE permission_requests SET status = 'expired' WHERE agent_id = $1 AND status = 'pending'",
    )
    .bind(agent_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

/// Node grants a call with a run permission profile (`rememberRunDecision`,
/// pipeline stage approvals) only for a pipeline caller; those grants are
/// not native, so such a caller is not prompted here (refuses, never allows).
#[must_use]
pub fn promptable(caller: &Caller) -> bool {
    !caller
        .metadata
        .get("pipelineId")
        .is_some_and(Value::is_string)
}
