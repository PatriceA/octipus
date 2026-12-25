//! The approval prompt of an attended ASK: `PermissionManager.requestApproval`,
//! `waitForApproval` and `cancelWaits` (src/security/permissions.ts).
//!
//! The `permission_requests` row is the hand-off. Whoever answers (Node's
//! permission routes and WS `permission.respond` while they stay Node's)
//! settles the row; the waiter here reads it back, so an answer given in
//! another process resumes the call.
//!
//! The new row is announced on [`REQUESTED_CHANNEL`]; the gateway turns that
//! into the `permission.request` event and the chat channels' prompts. Not
//! here: the phone push and the wait-state events. `flowConsent` is the
//! session's live label ([`crate::flow_guard::consent`]).

use std::time::Duration;

use octipus_agent::permissions::REQUESTED_CHANNEL;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::middleware::{Caller, DispatchError, audit};

// ponytail: the waiter polls the row. Node settles its waiter in memory;
// LISTEN/NOTIFY if the poll ever shows up.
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
        "flowConsent": crate::flow_guard::consent(db, &caller.session_id).await,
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
    // A lost notice still leaves the row in the pending list.
    if let Err(err) = sqlx::query("SELECT pg_notify($1, $2)")
        .bind(REQUESTED_CHANNEL)
        .bind(&id)
        .execute(db)
        .await
    {
        tracing::warn!(%err, request_id = id, "Approval request saved but not announced");
    }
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
