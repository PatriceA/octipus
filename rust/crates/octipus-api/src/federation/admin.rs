//! Install-admin federation operations.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get, post};
use serde_json::json;

use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

async fn unblock(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if id.len() != 26
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    {
        return Err(Failure::Validation("instance id".into()));
    }
    let Some(user) = p.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    if !user.is_admin {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required" }),
        ));
    }
    let actor = user.actor_user_id.as_deref().unwrap_or(&user.id);
    let mut tx = state.db()?.begin().await?;
    let result = sqlx::query(
        "UPDATE federation_instances SET status = 'active', blocked_by = NULL, blocked_at = NULL
         WHERE instance_id = $1",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Unknown instance" }),
        ));
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'federation_instance_unblocked', 'federation_instance', $2,
                 jsonb_build_object('instanceId', $2::text))",
    )
    .bind(actor)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(
        instance_id = id,
        by = actor,
        "Federation instance unblocked"
    );
    Ok(Reply::ok(json!({ "success": true })))
}

async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = crate::pipeline::guards::admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let rows: Vec<(String, String, String, String, Option<String>, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT f.instance_id, f.status, {}, {}, {},
                (SELECT count(*) FROM workspace_members m JOIN users u ON u.id = m.user_id
                 JOIN workspaces w ON w.id = m.workspace_id
                 WHERE u.kind = 'remote' AND w.kind = 'shared' AND u.remote_instance_id = f.instance_id)
             FROM federation_instances f ORDER BY f.last_seen DESC",
            crate::routes::spaces::iso("f.first_seen"),
            crate::routes::spaces::iso("f.last_seen"),
            crate::routes::spaces::iso("f.blocked_at"),
        )))
        .fetch_all(state.db()?)
        .await?;
    let instances: Vec<_> = rows.into_iter().map(|(id, status, first, last, blocked, memberships)| {
        let badge: String = id.chars().take(12).collect();
        json!({
            "instanceId": id, "badge": format!("[B:{badge}]"), "status": status, "firstSeen": first,
            "lastSeen": last, "blockedAt": blocked, "linkUp": state.federation_host.is_up(&id),
            "liveMemberships": memberships, "turnsInFlight": 0, "virtualConnections": 0,
        })
    }).collect();
    Ok(Reply::ok(json!({"instances":instances})))
}

async fn block(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if !valid_instance(&id) {
        return Err(Failure::Validation("params".into()));
    }
    if let Some((status, body)) = crate::pipeline::guards::admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let user = p
        .user
        .as_ref()
        .ok_or_else(|| Failure::internal("authenticated user missing"))?;
    let actor = user.actor_user_id.as_deref().unwrap_or(&user.id);
    let db = state.db()?;
    let result = sqlx::query(
        "UPDATE federation_instances SET status = 'blocked', blocked_by = $2::uuid, blocked_at = now()
         WHERE instance_id = $1",
    ).bind(&id).bind(actor).execute(db).await?;
    if result.rows_affected() == 0 {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({"error":"Unknown instance"}),
        ));
    }
    state
        .federation_host
        .close(&id, super::link::CLOSE_FORBIDDEN, "instance blocked");
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT u.id::text, u.username, m.workspace_id::text FROM users u
         JOIN workspace_members m ON m.user_id = u.id JOIN workspaces w ON w.id = m.workspace_id
         WHERE u.kind = 'remote' AND u.remote_instance_id = $1 AND w.kind = 'shared'",
    )
    .bind(&id)
    .fetch_all(db)
    .await?;
    let mut warnings = Vec::new();
    let mut removed = 0;
    for (target, handle, space) in rows {
        let result = match crate::routes::spaces::Sp::new(&state).await {
            Ok(sp) => {
                crate::routes::spaces::remove_remote_member(
                    &sp,
                    Some(actor),
                    &id,
                    &space,
                    &target,
                    &handle,
                )
                .await
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(member_warnings) => {
                removed += 1;
                if !member_warnings.is_empty() {
                    warnings.push(format!(
                        "{handle} in {space}: {}",
                        member_warnings.join("; ")
                    ));
                }
            }
            Err(err) => {
                let message = match err {
                    crate::routes::spaces::Refusal::Space(_, message) => message,
                    crate::routes::spaces::Refusal::Fail(err) => {
                        tracing::warn!(%err, %space, %target, "Could not remove blocked remote member");
                        "Internal error".into()
                    }
                    crate::routes::spaces::Refusal::Reply(_) => "Access denied".into(),
                };
                warnings.push(format!("{handle} in {space}: not removed ({message})"));
            }
        }
    }
    let mut details = json!({"instanceId":id,"membershipsRemoved":removed});
    let mut body = json!({"success":true,"membershipsRemoved":removed});
    if !warnings.is_empty() {
        body["warning"] = json!(warnings.join("; "));
        details["warnings"] = json!(warnings);
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1,'federation_instance_blocked','federation_instance',$2,$3::jsonb)",
    )
    .bind(actor)
    .bind(&id)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(Reply::ok(body))
}

fn valid_instance(id: &str) -> bool {
    id.len() == 26
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("admin"),
    };
    vec![
        (route("GET", "/api/admin/federation/instances"), get(list)),
        (
            route("POST", "/api/admin/federation/instances/{id}/block"),
            post(block),
        ),
        (
            route("POST", "/api/admin/federation/instances/{id}/unblock"),
            post(unblock),
        ),
    ]
}
