//! The approval prompt of an attended ASK, as a tool call uses it: write the
//! question, then wait for its answer.
//!
//! Both go through the process's [`PermissionManager`], which tells the
//! gateway's clients (`permission.request`, `permission.resolved`), the chat
//! channels and the agent's own waiting state. The `permission_requests` row
//! is the hand-off, so an answer given in another process resumes the call.
//! `flowConsent` is the session's live label ([`crate::flow_guard::consent`]).

use octipus_agent::permissions::{ApprovalError, ApprovalRequest, PermissionManager};
use serde_json::Value;
use sqlx::PgPool;
use std::sync::Arc;

use crate::middleware::{Caller, DispatchError};

/// The caller's manager. Without one (no gateway or agent host in this
/// process) the question is still written and read back; nobody is told.
fn manager(db: &PgPool, caller: &Caller) -> Arc<PermissionManager> {
    caller
        .permissions
        .clone()
        .unwrap_or_else(|| PermissionManager::new(db.clone()))
}

/// `requestApproval`: write the pending row and its audit row, and tell of
/// it; the id to [`wait`] on.
///
/// # Errors
/// The row cannot be written (the audit row is best effort).
pub async fn request(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    action: &str,
    args: &Value,
    tool_name: &str,
) -> Result<String, DispatchError> {
    let request = ApprovalRequest {
        user_id: caller.user_id.clone(),
        agent_id: caller.agent_id.clone(),
        tool_id: tool_id.to_owned(),
        action: action.to_owned(),
        args: args.clone(),
        session_id: Some(caller.session_id.clone()).filter(|s| !s.is_empty()),
        tool_name: Some(tool_name.to_owned()).filter(|n| !n.is_empty()),
        workspace_id: caller.workspace_id.clone(),
        flow_consent: crate::flow_guard::consent(db, &caller.session_id).await,
        cancel: None,
    };
    manager(db, caller)
        .request_approval(request)
        .await
        .map_err(|e: ApprovalError| DispatchError::Failed(e.to_string()))
}

/// `waitForApproval` without a deadline: whether the request was approved,
/// and what the person wrote with the answer. A denied or expired request is
/// not approved; dropping the wait expires it.
pub async fn wait(db: &PgPool, caller: &Caller, request_id: &str) -> (bool, Option<String>) {
    manager(db, caller)
        .wait_for_approval(request_id, Some(&caller.agent_id), None, None)
        .await
}
