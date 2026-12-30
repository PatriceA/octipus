//! A monitor samples its source as the session owner, under the arming role's
//! current tool scope. Only native, declared read actions can be sampled.

use std::sync::Arc;

use octipus_tools::monitor::READ_PERMISSION;
use octipus_tools::permissions::{self, Level, Rules, Scope};
use serde_json::{Value, json};

use crate::AppState;
use crate::monitors::Monitor;
use crate::turn_tools::{AgentRef, Turn};

const BROWSER_OBSERVE: &str = "browser-ext__observe";

fn browser_args(source: &Value) -> Result<Value, String> {
    let tab = source
        .get("tabId")
        .filter(|value| {
            value.as_f64().is_some_and(|tab| {
                (0.0..=9_007_199_254_740_991.0).contains(&tab) && tab.fract() == 0.0
            })
        })
        .ok_or("Browser monitor requires an exact tab ID")?;
    let url = source["url"]
        .as_str()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .and_then(|url| {
            url::Url::parse(url)
                .ok()
                .filter(url::Url::has_host)
                .map(|_| url)
        })
        .ok_or("Browser monitor requires an exact HTTP(S) URL")?;
    let selector = source["selector"]
        .as_str()
        .filter(|value| !value.trim().is_empty() && value.encode_utf16().count() <= 500)
        .ok_or("Browser monitor requires a status element selector")?;
    Ok(json!({ "tabId": tab, "url": url, "selector": selector }))
}

pub(crate) async fn observe(state: &Arc<AppState>, row: &Monitor) -> Result<Value, String> {
    let source = if row.source["kind"] == "event" {
        row.source
            .get("fallback")
            .ok_or("Missing monitor fallback")?
    } else {
        &row.source
    };
    let (name, args) = match source["kind"].as_str() {
        Some("browser") => (BROWSER_OBSERVE, browser_args(source)?),
        Some("tool") => {
            let name = source["name"].as_str().ok_or("Missing monitor tool name")?;
            let args = match source.get("args") {
                Some(args) if args.is_object() => args.clone(),
                None => json!({}),
                _ => return Err("Invalid monitor tool arguments".into()),
            };
            let args = if name == BROWSER_OBSERVE {
                browser_args(&args)?
            } else {
                args
            };
            (name, args)
        }
        _ => return Err("Source does not define a monitor probe".into()),
    };
    let group = if name == "get_pipeline_status" {
        "monitor"
    } else {
        name.split_once("__").ok_or("Unknown monitor probe")?.0
    };

    let db = &state
        .native
        .as_ref()
        .ok_or("Monitor storage unavailable")?
        .db;
    // Validate the captured generation and ownership again immediately before
    // reading, including when a legacy row has no explicit personal workspace.
    let (workspace, default_workspace): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT s.workspace_id::text,
                (SELECT w.id::text FROM workspaces w
                 WHERE w.user_id = s.user_id AND w.kind = 'personal'
                   AND w.is_default AND w.archived_at IS NULL LIMIT 1)
           FROM sessions s JOIN users u ON u.id = s.user_id
          WHERE s.id::text = $1 AND s.user_id::text = $2 AND u.is_active
            AND s.kind = 'chat' AND s.status::text = 'active'
            AND coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '') = $3
            AND (s.workspace_id IS NULL OR EXISTS (
                 SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id
                   AND w.user_id = s.user_id AND w.kind = 'personal'
                   AND w.archived_at IS NULL))",
    )
    .bind(&row.session_id)
    .bind(&row.user_id)
    .bind(&row.generation)
    .fetch_optional(db)
    .await
    .map_err(|_| "Could not read the monitor session")?
    .ok_or("Monitor session is no longer active in a personal workspace")?;

    let permitted: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM roles
                            WHERE role = $1 AND jsonb_typeof(tool_ids) = 'array' AND tool_ids ? $2)")
            .bind(&row.role)
            .bind(group)
            .fetch_one(db)
            .await
            .map_err(|_| "Could not read the monitor role")?;
    if !permitted {
        return Err("Probe is outside this agent’s tool scope".into());
    }

    if name == "get_pipeline_status" {
        return pipeline_status(state, row, workspace, args).await;
    }

    let workspace_id = if name == BROWSER_OBSERVE {
        // Keep the session's saved Login scope, including a legacy NULL.
        workspace
    } else {
        Some(
            workspace
                .or(default_workspace)
                .ok_or("Monitor has no personal workspace")?,
        )
    };
    let turn = Turn {
        agent: AgentRef::Fixed(row.id.clone()),
        session_id: row.session_id.clone(),
        user_id: row.user_id.clone(),
        workspace_id,
        role: row.role.clone(),
        root: false,
        topic: Some("general".into()),
        model_name: None,
        funding: None,
        trigger: "monitor".into(),
        asked: crate::turn_tools::Asked::Nobody,
        companion_revision: None,
    };
    crate::turn_tools::monitor_value(state, turn, name, args).await
}

async fn pipeline_status(
    state: &Arc<AppState>,
    row: &Monitor,
    workspace: Option<String>,
    mut args: Value,
) -> Result<Value, String> {
    let native = state.native.as_ref().ok_or("Monitor storage unavailable")?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or("Settings unavailable")?;
    let modules = crate::routes::tool_registry::modules_on(&settings.modules_enabled);
    if !crate::routes::tool_registry::is_tool_on("monitor", &modules) {
        return Err("The monitor tool is disabled".into());
    }

    // Apply monitor.read policy before the swarm tool checks pipeline ownership.
    args["includeHistory"] = Value::Bool(false);
    let scope = Scope {
        user_id: row.user_id.clone(),
        session_id: row.session_id.clone(),
        workspace_id: workspace.clone(),
        email: false,
        account_authority: false,
    };
    let policy = permissions::check(
        &native.db,
        &Rules::from_setting(Some(&settings.permission_rules)),
        &scope,
        "monitor",
        "read",
        args.as_object()
            .ok_or("Missing pipeline status arguments")?,
        Some(&READ_PERMISSION),
        false,
    )
    .await?;
    if policy.level != Level::Allow {
        return Err("Pipeline status needs approval or is denied by monitor.read policy".into());
    }
    let caller = crate::swarm_host::Caller {
        state: Arc::downgrade(state),
        db: native.db.clone(),
        user_id: row.user_id.clone(),
        session_id: row.session_id.clone(),
        workspace_id: workspace,
        parent: AgentRef::Fixed(row.id.clone()),
        original_request: String::new(),
        monitor: true,
        unattended: true,
        asked: crate::turn_tools::Asked::Nobody,
    };
    let status = crate::pipeline_tools::call(&caller, "get_pipeline_status", args).await?;
    serde_json::from_str(&status).map_err(|_| "Invalid pipeline status response".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_probe_uses_only_exact_saved_arguments() {
        let source = json!({
            "kind": "browser", "tabId": 4, "url": "https://example.test/jobs/2",
            "selector": "[data-status]", "condition": {"path": "text"},
        });
        assert_eq!(
            browser_args(&source).unwrap(),
            json!({"tabId": 4, "url": "https://example.test/jobs/2", "selector": "[data-status]"})
        );
        for (field, invalid) in [
            ("tabId", json!(1.5)),
            ("url", json!("file:///workspace")),
            ("selector", json!(" ")),
        ] {
            let mut source = source.clone();
            source[field] = invalid;
            assert!(browser_args(&source).is_err());
        }
    }
}
