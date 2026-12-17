//! Per-user heartbeat roles across personal workspaces.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::permissions::{self, Rules};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{ACTIVE, locale_sorted, scope};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, settings::truthy};

pub(crate) async fn list_role_agents(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, _, _) = scope_or_reply!(principal);
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let db = &native.db;
    let settings = native.settings().current().await;
    let enabled = settings
        .as_ref()
        .and_then(|s| s.service.get("heartbeat.enabled"))
        .map_or_else(
            || {
                native
                    .settings()
                    .env()
                    .get("HEARTBEAT_ENABLED")
                    .is_some_and(|v| v == "true")
            },
            truthy,
        );
    let permission_rules = Rules::from_setting(settings.as_ref().map(|s| &s.permission_rules));
    let (role_rows, allowed) = tokio::join!(
        roles(db, user),
        board_writes_allowed(db, user, &permission_rules)
    );
    Ok(Reply::ok(json!({
        "roles": role_rows?,
        "boardWritesAllowed": allowed,
        "heartbeatEnabled": enabled,
    })))
}

async fn roles(db: &PgPool, user: &str) -> Result<Vec<Value>, Failure> {
    let counts: Vec<(String, i32, i32)> = sqlx::query_as(
        "SELECT assignee_ref, count(*)::int, (count(*) FILTER (WHERE status::text = ANY($2)))::int
         FROM tasks t WHERE user_id = $1::uuid AND assignee_kind = 'role' AND assignee_ref <> ''
           AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = t.workspace_id AND w.kind = 'personal'))
         GROUP BY assignee_ref",
    )
    .bind(user)
    .bind(&ACTIVE[..])
    .fetch_all(db)
    .await?;
    let hooks: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT id::text, trigger_config::text, is_enabled FROM hooks
         WHERE user_id = $1::uuid AND trigger = 'heartbeat'
         ORDER BY is_enabled DESC, created_at, id",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let known: HashSet<_> = super::super::roles::registry(db)
        .await?
        .into_iter()
        .filter(super::super::roles::Entry::loaded)
        .map(|entry| entry.role)
        .collect();
    let mut rows = HashMap::new();
    let row = |role: &str, total: i32, active: i32| {
        json!({
            "role": role, "activeTasks": active, "totalTasks": total, "enabled": false,
            "inherited": false, "hookId": null, "known": known.contains(role), "pipelineTemplate": null,
        })
    };
    for (role, total, active) in counts {
        let view = row(&role, total, active);
        rows.insert(role, view);
    }
    let mut personal_enabled = false;
    for (id, conf, enabled) in hooks {
        let conf: Value =
            serde_json::from_str(&conf).map_err(|err| Failure::internal(err.to_string()))?;
        personal_enabled |= conf["role"].is_null() && enabled;
        let Some(role) = conf["role"].as_str().filter(|role| valid_role(role)) else {
            continue;
        };
        let view = rows
            .entry(role.to_owned())
            .or_insert_with(|| row(role, 0, 0));
        if view["hookId"].is_null() {
            view["hookId"] = json!(id);
            view["enabled"] = json!(enabled);
            view["pipelineTemplate"] = json!(
                conf["pipelineTemplate"]
                    .as_str()
                    .filter(|value| !value.is_empty())
            );
        }
    }
    let rows = rows
        .into_values()
        .map(|mut view| {
            if view["hookId"].is_null() && view["known"] == true {
                view["inherited"] = json!(true);
                view["enabled"] = json!(personal_enabled);
            }
            view
        })
        .collect();
    locale_sorted(db, rows, |view| view["role"].as_str().unwrap_or_default()).await
}

fn valid_role(role: &str) -> bool {
    let bytes = role.as_bytes();
    matches!(bytes, [first, rest @ ..] if first.is_ascii_lowercase()
        && rest.len() < 64
        && rest.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')))
}

async fn board_writes_allowed(db: &PgPool, user: &str, rules: &Rules) -> bool {
    let scope = permissions::Scope {
        user_id: user.into(),
        ..Default::default()
    };
    let manifest = super::tool::PERMISSIONS
        .iter()
        .find(|p| p.action == "write");
    let check = permissions::check(
        db,
        rules,
        &scope,
        "tasks",
        "write",
        &Map::new(),
        manifest,
        false,
    )
    .await;
    let check = match check {
        Ok(check) => check,
        Err(err) => {
            tracing::warn!(%err, "Heartbeat task permission check failed");
            return false;
        }
    };
    let caller = Caller {
        user_id: user.into(),
        attended: Some(false),
        trigger: "schedule".into(),
        role: "general".into(),
        ..Default::default()
    };
    match route_approval(
        db,
        &caller,
        &ApprovalCall::bare("tasks", "write"),
        check.level,
        check.reason,
        check.source,
    )
    .await
    {
        Ok(routed) => routed.route == Route::Execute,
        Err(err) => {
            tracing::warn!(%err, "Heartbeat task approval routing failed");
            false
        }
    }
}
