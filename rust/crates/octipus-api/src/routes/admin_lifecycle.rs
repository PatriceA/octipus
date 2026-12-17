//! Account deactivation (src/security/user-lifecycle.ts): `setUserActive`,
//! the one writer of `users.is_active`, and the consequences it applies at
//! once — sessions revoked, sockets closed, agents stopped, permission
//! requests expired, impersonations of the account ended, the user's space
//! work paused — plus `onUserChanged` (change mark, gateway connections
//! closed with 4004).
//!
//! Used by the dark SCIM routes ([`super::scim`]); the admin user writes of
//! the joint cutover (c9764a53) call it too.

use std::sync::Arc;

use octipus_agent::permissions::PermissionManager;
use octipus_db::kv;
use octipus_security::tokens::user_sessions_key;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::Failure;
use crate::routes::spaces;

/// `DEACTIVATED_CLOSE_CODE`: sockets of a deactivated account.
pub(crate) const DEACTIVATED_CLOSE_CODE: u16 = 4001;
/// `USER_CHANGED_CLOSE_CODE`: gateway connections whose user changed.
pub(crate) const USER_CHANGED_CLOSE_CODE: u16 = 4004;

/// `SetUserActiveOutcome`, without the row (the callers re-read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// `failed` names the consequences that failed (each is logged).
    Changed {
        failed: Vec<&'static str>,
    },
    Unchanged,
    /// A SCIM re-activation of an account someone else switched off.
    Refused,
    NotFound,
}

/// `setUserActive(userId, active, actor, source)`. `source` is `admin` or
/// `scim:<orgId>`; `actor` the admin's id (`None` for a SCIM token).
pub(crate) async fn set_user_active(
    state: &Arc<AppState>,
    db: &PgPool,
    user_id: &str,
    active: bool,
    actor: Option<&str>,
    source: &str,
) -> Result<Outcome, Failure> {
    let row: Option<(bool, Option<String>)> =
        sqlx::query_as("SELECT is_active, deactivated_by FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    let Some((is_active, deactivated_by)) = row else {
        return Ok(Outcome::NotFound);
    };
    if is_active == active {
        // An admin's deactivation of an account SCIM already switched off is
        // recorded all the same, so that org's later `active: true` cannot undo it.
        if !active && source == "admin" && deactivated_by.as_deref() != Some("admin") {
            let claimed: Option<String> = sqlx::query_scalar(
                "UPDATE users SET deactivated_by = 'admin', updated_at = now()
                 WHERE id = $1::uuid AND is_active = false RETURNING username",
            )
            .bind(user_id)
            .fetch_optional(db)
            .await?;
            if let Some(username) = claimed {
                let mut details = json!({
                    "isActive": false, "source": source,
                    "previousDeactivatedBy": deactivated_by, "targetUser": username,
                });
                if let Some(a) = actor {
                    details["byAdmin"] = json!(a);
                }
                audit_user_updated(db, actor.unwrap_or(user_id), user_id, &details).await?;
            }
        }
        return Ok(Outcome::Unchanged);
    }
    if active && source != "admin" && deactivated_by.as_deref() != Some(source) {
        tracing::warn!(
            user_id,
            source,
            ?deactivated_by,
            "Re-activation refused: deactivated by someone else"
        );
        return Ok(Outcome::Refused);
    }
    // Conditional on the flag still being what was read, so two writers racing
    // cannot both run the consequences.
    let updated: Option<String> = sqlx::query_scalar(
        "UPDATE users SET is_active = $2, deactivated_by = CASE WHEN $2 THEN NULL ELSE $3 END, updated_at = now()
         WHERE id = $1::uuid AND is_active = NOT $2 RETURNING username",
    )
    .bind(user_id)
    .bind(active)
    .bind(source)
    .fetch_optional(db)
    .await?;
    let Some(username) = updated else {
        let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1::uuid")
            .bind(user_id)
            .fetch_optional(db)
            .await?;
        return Ok(if exists.is_some() {
            Outcome::Unchanged
        } else {
            Outcome::NotFound
        });
    };
    let mut details = json!({ "isActive": active, "source": source, "targetUser": username });
    if let Some(a) = actor {
        details["byAdmin"] = json!(a);
    }
    audit_user_updated(db, actor.unwrap_or(user_id), user_id, &details).await?;
    tracing::warn!(
        user_id,
        active,
        source,
        actor,
        "{}",
        if active {
            "User re-activated"
        } else {
            "User deactivated"
        }
    );
    on_user_changed(state, user_id);
    let failed = if active {
        apply_reactivation(state, db, user_id).await
    } else {
        apply_deactivation(state, db, user_id, actor.unwrap_or(user_id), source).await
    };
    Ok(Outcome::Changed { failed })
}

async fn audit_user_updated(
    db: &PgPool,
    actor: &str,
    target: &str,
    details: &Value,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'user_updated', 'user', $2, $3::jsonb)",
    )
    .bind(actor)
    .bind(target)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// `onUserChanged`: mark first (a socket still authenticating closes itself
/// when it registers), then close the user's gateway connections.
pub(crate) fn on_user_changed(state: &AppState, user_id: &str) {
    if let Some(gateway) = state.gateway() {
        gateway.user_changes().mark_user_changed(user_id);
        gateway.close_user_connections(user_id, USER_CHANGED_CLOSE_CODE, "Account changed");
    }
}

/// Run one lifecycle step; a failure is logged and its name returned.
fn settle(user_id: &str, step: &'static str, ok: bool, failed: &mut Vec<&'static str>) {
    if !ok {
        tracing::error!(user_id, step, "Account lifecycle step failed");
        failed.push(step);
    }
}

/// `applyDeactivation`: every step runs even when another failed.
// ponytail: approvals (`AgentService.expireApprovalsForUser`) and room turns
// (`dropAllRoomTurnsOf`) live in Node's in-process agent runtime until the
// cutover (c9764a53) moves them; this process holds none of either.
async fn apply_deactivation(
    state: &Arc<AppState>,
    db: &PgPool,
    user_id: &str,
    actor_id: &str,
    source: &str,
) -> Vec<&'static str> {
    let mut failed = vec![];
    settle(
        user_id,
        "revoke sessions",
        revoke_all_for_user(db, user_id).await.is_ok(),
        &mut failed,
    );
    state.browser_bridge().close_user_sockets(
        user_id,
        DEACTIVATED_CLOSE_CODE,
        "Account deactivated",
    );
    // The shared manager wakes the user's waiting agents and publishes
    // `permission.resolved`; without a gateway there is neither to reach.
    let permissions = match state.gateway_handler() {
        Some(dispatcher) => {
            let _stopped = dispatcher.agents().stop_user(user_id, None);
            Arc::clone(dispatcher.permissions())
        }
        None => PermissionManager::new(db.clone()),
    };
    settle(
        user_id,
        "expire permission requests",
        permissions.expire_for_user(user_id).await.is_ok(),
        &mut failed,
    );
    settle(
        user_id,
        "expire approvals",
        state
            .approvals
            .expire_scope(state, Some(user_id), None, "Account deactivated")
            .await
            .is_ok(),
        &mut failed,
    );
    settle(
        user_id,
        "end impersonations",
        end_for_target(db, user_id).await.is_ok(),
        &mut failed,
    );
    settle(
        user_id,
        "spaces",
        on_account_deactivated(state, db, user_id, actor_id, source)
            .await
            .is_ok(),
        &mut failed,
    );
    failed
}

/// `applyReactivation`: the data sources the deactivation paused resume.
async fn apply_reactivation(state: &AppState, db: &PgPool, user_id: &str) -> Vec<&'static str> {
    let mut failed = vec![];
    let ok = async {
        let sp = spaces::Sp::new(state).await?;
        for ws in spaces_of(db, user_id).await? {
            spaces::sync_data_sources(&sp, &ws, user_id).await?;
        }
        spaces::Out::Ok(())
    }
    .await
    .is_ok();
    settle(user_id, "spaces", ok, &mut failed);
    failed
}

/// `SessionManager.revokeAllForUser`: every session of the user's index, then
/// the index.
async fn revoke_all_for_user(db: &PgPool, user_id: &str) -> Result<usize, sqlx::Error> {
    let index_key = user_sessions_key(user_id);
    let hashes: Vec<Value> = match kv::get(db, &index_key).await? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        None => vec![],
    };
    for hash in &hashes {
        if let Some(h) = hash.as_str() {
            kv::delete(db, &format!("session:{h}")).await?;
        }
    }
    kv::delete(db, &index_key).await?;
    tracing::info!(user_id, count = hashes.len(), "All user sessions revoked");
    Ok(hashes.len())
}

/// `ImpersonationManager.endForTarget(userId, 'target_inactive')`.
async fn end_for_target(db: &PgPool, target: &str) -> Result<usize, sqlx::Error> {
    let ended: Vec<(String, String)> = sqlx::query_as(
        "UPDATE impersonation_sessions SET ended_at = now() AT TIME ZONE 'UTC', ended_reason = 'target_inactive'
         WHERE target_user_id = $1::uuid AND ended_at IS NULL
         RETURNING id::text, actor_user_id::text",
    )
    .bind(target)
    .fetch_all(db)
    .await?;
    for (id, actor) in &ended {
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
             VALUES ($1, 'logout', 'impersonation_session', $2, $3::jsonb)",
        )
        .bind(actor)
        .bind(id)
        .bind(
            json!({ "impersonate": true, "targetUserId": target, "endedReason": "target_inactive" })
                .to_string(),
        )
        .execute(db)
        .await?;
    }
    if !ended.is_empty() {
        tracing::warn!(target, count = ended.len(), "Admin impersonation ended");
    }
    Ok(ended.len())
}

/// `spacesOf`: the shared spaces the user is a member of.
async fn spaces_of(db: &PgPool, user_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.workspace_id::text FROM workspace_members m
         INNER JOIN workspaces w ON w.id = m.workspace_id
         WHERE m.user_id = $1::uuid AND w.kind = 'shared'",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
}

/// `onAccountDeactivated` (core/spaces/membership.ts): queued jobs cancelled
/// and data sources paused in every space, sponsored work paused and audited.
async fn on_account_deactivated(
    state: &Arc<AppState>,
    db: &PgPool,
    user_id: &str,
    actor_id: &str,
    source: &str,
) -> spaces::Out<()> {
    let ws_ids = spaces_of(db, user_id).await?;
    let sponsored: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM workspaces WHERE sponsor_user_id = $1::uuid AND kind = 'shared'",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    // `runSteps`: each step runs, the first failure is reported.
    let mut result = Ok(());
    for ws in &ws_ids {
        if let Err(e) = spaces::cancel_queued_jobs(db, ws, Some(user_id)).await {
            result = result.and(Err(e));
        }
    }
    let sp = spaces::Sp::new(state).await?;
    for ws in &ws_ids {
        if let Err(e) = spaces::sync_data_sources(&sp, ws, user_id).await {
            result = result.and(Err(e));
        }
    }
    for ws in &sponsored {
        // `pauseSponsoredWork`.
        if let Some(dispatcher) = state.gateway_handler() {
            let _stopped = dispatcher
                .agents()
                .stop_workspace(ws, None, Some("sponsor"));
        }
        let audited = async {
            let mut c = db.acquire().await?;
            spaces::audit(
                &mut c,
                actor_id,
                "space_updated",
                ws,
                None,
                json!({ "field": "funding", "reason": "sponsor_deactivated", "sponsor": user_id, "source": source }),
            )
            .await
        };
        if let Err(e) = audited.await {
            result = result.and(Err(e));
        }
    }
    result
}
