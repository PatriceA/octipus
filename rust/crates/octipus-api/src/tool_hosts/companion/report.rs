//! The Companion report tools (src/tools/companion/index.ts): `report` (a
//! background check-in tells the owner one thing, behind the report gate),
//! `request_briefing` (one read-only handoff of adopted work) and
//! `heartbeat_status` (a read of the role-agents view).
//!
//! Registry seam: [`handlers`] lists the tools served, [`Companion::report`]
//! runs one by name (`None`: not this module's).

use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use octipus_tools::{Handler, ToolContext, ToolError};
use serde_json::{Map, Value, json};

use super::super::route::{failed, schema, value};
use super::Companion;
use crate::companion_supervisor::{Scope, briefing, reports};
use crate::pipeline::Principal;
use crate::pipeline::workspace::is_uuid;
use crate::routes::companion as routes;
use crate::routes::tasks;

const HEARTBEAT_NOTE: &str = "Assign the todo to this role. A ready task is considered at its next eligible heartbeat; quiet hours, budgets, active checkouts and higher-priority tasks can defer it. Configure role agents on the To-Do List page and heartbeat in Settings.";

/// The tools this module serves.
pub(super) fn handlers() -> Vec<Handler> {
    let uuid = |d: &str| json!({ "type": "string", "format": "uuid", "description": d });
    vec![
        Handler {
            name: "request_briefing",
            description: "Request one internal read-only handoff for unfamiliar adopted work, only if you do not already know its context. Reuses the saved report for the conversation lifetime. Never brief sessions you created. Use refresh only when a full replacement handoff is specifically necessary; ordinary updates do not need one. Read the completed report with read_report.",
            parameters: schema(
                &json!({
                    "id": uuid("Goal ID"),
                    "sessionId": uuid("An adopted session linked to the goal"),
                    "requestKey": uuid("Stable request key; reuse it after a lost response"),
                    "refresh": { "type": "boolean" },
                }),
                &["id", "sessionId", "requestKey"],
            ),
            permission_action: "execute",
        },
        Handler {
            name: "report",
            description: "Background check-ins only: tell the owner one thing they need to know. Your check-in reply itself is private. The server delivers the report only for strong evidence, real impact, and a new matter or a material change since the owner was last told; otherwise it is recorded on the Companion page. Never use it for routine progress or to repeat an unanswered report.",
            parameters: schema(
                &reports::schema_properties(),
                &["matter", "impact", "evidence", "message"],
            ),
            // Like send_status_update it only writes to the owner's own Companion
            // chat, so it sits under 'read': a write-level ASK would prompt on
            // every background check-in.
            permission_action: "read",
        },
        Handler {
            name: "heartbeat_status",
            description: "Check whether a role can pick up parked todo ideas on its next eligible heartbeat. Does not enable automation, grant permissions or start work. Normal heartbeat also respects quiet hours, budgets and task leases.",
            parameters: schema(
                &json!({ "role": { "type": "string", "pattern": "^[a-z][a-z0-9_-]{0,63}$", "default": "general" } }),
                &[],
            ),
            permission_action: "read",
        },
    ]
}

fn valid_role(role: &str) -> bool {
    let b = role.as_bytes();
    matches!(b, [first, rest @ ..] if first.is_ascii_lowercase() && rest.len() < 64
        && rest.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-')))
}

impl Companion {
    /// `Some(result)` when `name` is one of [`handlers`].
    pub(super) async fn report(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Option<Result<Value, ToolError>> {
        Some(match name {
            "report" => self.file_report(args, ctx, p).await,
            "request_briefing" => self.request_briefing(args, ctx, p).await,
            "heartbeat_status" => self.heartbeat_status(args, ctx, p).await,
            _ => return None,
        })
    }

    /// `service(context).readSettings()`, as the tool reads it.
    async fn settings(&self, p: &Principal) -> Result<Value, ToolError> {
        let st = value(
            routes::get_settings(State(Arc::clone(&self.front.state)), Extension(p.clone())).await,
        )?;
        match st.get("error") {
            Some(e) => Err(failed(super::super::route::string_of(e))),
            None => Ok(st),
        }
    }

    async fn file_report(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        if ctx.trigger == "user" {
            return Err(ToolError::NotExecuted(
                "In an owner turn, answer the owner directly instead of filing a report".into(),
            ));
        }
        let st = self.settings(p).await?;
        if st["supervisorSessionId"].as_str() != Some(ctx.session_id.as_str()) {
            return Err(ToolError::NotExecuted(
                "Only the Companion supervisor can file reports".into(),
            ));
        }
        let raw = Value::Object(args.clone());
        let input = reports::parse_input(&raw).map_err(failed)?;
        if let Some(goal) = &input.goal_id
            && let Err(e) = self.read_goal(goal, ctx).await?
        {
            return Ok(e);
        }
        // What this check-in read decides whether its words may go to third-party chats.
        self.levels.settle().await;
        let db = self.front.state.db().map_err(|e| failed(e.to_string()))?;
        let level: Option<i16> =
            sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
                .bind(&ctx.session_id)
                .fetch_optional(db)
                .await
                .map_err(|e| failed(e.to_string()))?
                .flatten();
        let raised = octipus_tools::session_level::raised_level(&ctx.session_id);
        let level = raised.max(level.map(i64::from));
        let label = octipus_tools::flow_guard::session(db, &ctx.session_id).await;
        let secret = octipus_tools::flow_guard::label_holds(&label.label, "secret");
        let external = reports::external_chats_allowed(level, &json!({ "secret": secret }));
        let scope = Scope {
            user_id: ctx.user_id.clone(),
            workspace_id: ctx.workspace_id.clone().unwrap_or_default(),
        };
        reports::file_report_with(
            db,
            &scope,
            &ctx.session_id,
            &raw,
            chrono::Utc::now(),
            external,
        )
        .await
        .map_err(|e| failed(e.to_string()))
    }

    async fn request_briefing(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let id = Self::uuid(args, "id")?;
        let session = Self::uuid(args, "sessionId")?;
        let key = Self::uuid(args, "requestKey")?;
        let refresh = match args.get("refresh") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(failed("refresh: Invalid input: expected boolean")),
        };
        let authority = self.mutation(ctx, p, Some(&id), false).await?;
        let detail = match self.read_goal(&id, ctx).await? {
            Ok(d) => d,
            Err(e) => return Ok(e),
        };
        self.carry_session(&session, ctx).await?;
        let created = detail["links"].as_array().is_some_and(|links| {
            links
                .iter()
                .any(|l| l["sessionId"] == json!(session) && l["origin"] == json!("created"))
        });
        if created {
            return Ok(json!({
                "status": "not_needed",
                "note": "You created this session; use its known context and saved work.",
            }));
        }
        let (Some(workspace), true) = (ctx.workspace_id.as_deref(), is_uuid(&ctx.user_id)) else {
            return Err(failed(
                "Companion supervision requires your personal workspace",
            ));
        };
        let authority = authority.map(|a| briefing::Authority {
            settings_id: a.settings_id,
            revision: a.revision,
        });
        briefing::request(
            self.front.state.db().map_err(|e| failed(e.to_string()))?,
            &ctx.user_id,
            workspace,
            &id,
            &session,
            &key,
            refresh,
            authority.as_ref(),
        )
        .await
        .map_err(|e| failed(e.to_string()))
        .map(|r| r.unwrap_or_else(|m| json!({ "error": m })))
    }

    async fn heartbeat_status(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let role = match args.get("role") {
            None | Some(Value::Null) => "general".to_owned(),
            Some(Value::String(r)) if valid_role(r) => r.clone(),
            Some(_) => return Err(failed("role: Invalid string: must match pattern")),
        };
        self.settings(p).await?;
        self.carry(ctx, None, &Value::Null, &["private"]).await?;
        let view = value(
            tasks::list_role_agents(State(Arc::clone(&self.front.state)), Extension(p.clone()))
                .await,
        )?;
        if view.get("error").is_some() {
            return Ok(view);
        }
        let row = view["roles"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["role"] == json!(role)));
        let heartbeat = view["heartbeatEnabled"] == json!(true);
        let enabled = row.is_some_and(|r| r["enabled"] == json!(true));
        let board = view["boardWritesAllowed"] == json!(true);
        Ok(json!({
            "role": role,
            "heartbeatEnabled": heartbeat,
            "roleEnabled": enabled,
            "boardWritesAllowed": board,
            "readyForEligibleHeartbeat": heartbeat && enabled && board,
            "note": HEARTBEAT_NOTE,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_follow_the_node_pattern() {
        assert!(valid_role("general"));
        assert!(valid_role("a-b_9"));
        assert!(!valid_role("General"));
        assert!(!valid_role("9a"));
        assert!(!valid_role(&format!("a{}", "b".repeat(64))));
        assert!(valid_role(&format!("a{}", "b".repeat(63))));
    }

    #[test]
    fn three_tools_are_served_under_node_permissions() {
        let h = handlers();
        let by = |n: &str| h.iter().find(|x| x.name == n).map(|x| x.permission_action);
        assert_eq!(by("report"), Some("read"));
        assert_eq!(by("request_briefing"), Some("execute"));
        assert_eq!(by("heartbeat_status"), Some("read"));
    }
}
