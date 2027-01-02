//! The `skill-distill` tool group (src/tools/skill-distill/index.ts): distils
//! a reusable skill from the recent conversation, given text or a verified
//! trajectory run, and files it as a *pending* skill proposal for review. It
//! never creates a live skill: promotion is the approve route's.
//!
//! `source = 'run'` (the post-task offer's own source) is not served here:
//! the offer's accept still answers `failed` in the sessions route.

use std::sync::Arc;

use octipus_models::content::Content;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};

use super::route::{block, failed, string_of};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::routes::skill_proposals::distill::{
    distill_to_proposal, read_trajectory_line, trajectory_material,
};
use crate::routes::trajectories::{ROW_JSON, SCOPE};

const ID: &str = "skill-distill";

const PERMISSIONS: &[Permission] = &[Permission {
    action: "distill",
    description: "Distil and propose a new skill",
    default_level: Level::Allow,
    dangerous: false,
}];

pub(crate) struct SkillDistill {
    state: Arc<AppState>,
    handlers: Vec<Handler>,
}

impl SkillDistill {
    pub(crate) fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            handlers: vec![Handler {
                name: "distill_skill",
                description: "Distil a reusable skill from recent conversation (source='conversation') or provided text (source='text' with `content`). Files a PENDING skill proposal for human review — it does not create a live skill. Returns the proposal, or a no-op when there is nothing worth saving.",
                parameters: parameter_schema(&[
                    (
                        "source",
                        "string",
                        "Where to distil from: 'conversation' (recent session turns), 'text', or 'trajectory'",
                        true,
                        None,
                    ),
                    (
                        "content",
                        "string",
                        "The source text when source='text'",
                        false,
                        None,
                    ),
                    (
                        "name",
                        "string",
                        "Name for the skill, e.g. the one the user gave it. Omit to have one chosen.",
                        false,
                        None,
                    ),
                    (
                        "ref",
                        "string",
                        "A trajectory run id when source='trajectory'",
                        false,
                        None,
                    ),
                ]),
                permission_action: "distill",
            }],
        }
    }

    /// The material and its provenance, or the tool result to return as is.
    async fn gather(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Result<(String, String), Value>, ToolError> {
        let db = self.state.db().map_err(|e| failed(e.to_string()))?;
        let sql = |e: sqlx::Error| failed(e.to_string());
        let source = args
            .get("source")
            .map_or_else(|| "conversation".to_owned(), string_of);
        let arg = |k: &str| args.get(k).map_or_else(String::new, string_of);
        match source.as_str() {
            "text" => {
                let material = octipus_models::js::trim(&arg("content")).to_owned();
                Ok(if material.is_empty() {
                    Err(json!({ "error": "source='text' requires a non-empty `content`" }))
                } else {
                    // The agent wrote it in this conversation.
                    Ok((
                        material,
                        if ctx.session_id.is_empty() {
                            "text".into()
                        } else {
                            format!("text:session:{}", ctx.session_id)
                        },
                    ))
                })
            }
            "run" => Ok(Err(
                json!({ "error": "source='run' is only for an accepted distil offer" }),
            )),
            "trajectory" => {
                self.trajectory(octipus_models::js::trim(&arg("ref")), ctx)
                    .await
            }
            _ => {
                let rows: Vec<(String, String)> = if is_uuid(&ctx.session_id) {
                    sqlx::query_as(
                        "SELECT m.role::text, m.content FROM messages m
                          WHERE m.session_id = $1::uuid AND coalesce(m.metadata->>'visibility','visible') <> 'internal'
                            AND m.role::text IN ('user', 'assistant')
                          ORDER BY m.created_at DESC, m.id DESC LIMIT 30",
                    )
                    .bind(&ctx.session_id)
                    .fetch_all(db)
                    .await
                    .map_err(sql)?
                } else {
                    vec![]
                };
                let material = rows
                    .iter()
                    .rev()
                    .map(|(r, c)| format!("{r}: {c}"))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let material = octipus_models::js::trim(&material).to_owned();
                Ok(if material.is_empty() {
                    Err(json!({ "error": "No recent conversation to distil from" }))
                } else {
                    Ok((material, format!("session:{}", ctx.session_id)))
                })
            }
        }
    }

    /// `gatherTrajectory`: only a verified-good run of the caller's personal scope.
    async fn trajectory(
        &self,
        run: &str,
        ctx: &ToolContext,
    ) -> Result<Result<(String, String), Value>, ToolError> {
        let db = self.state.db().map_err(|e| failed(e.to_string()))?;
        let sql = |e: sqlx::Error| failed(e.to_string());
        if run.is_empty() {
            return Ok(Err(
                json!({ "error": "source='trajectory' requires `ref` (a trajectory run id)" }),
            ));
        }
        // A proposal is personal: a space's runs never become one.
        if ctx.in_space {
            return Ok(Err(
                json!({ "error": "source='trajectory' is not available in a shared space: a skill proposal is personal" }),
            ));
        }
        let found: Option<String> = if is_uuid(run) {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {ROW_JSON} FROM trajectory_runs t WHERE t.id = $3::uuid AND {SCOPE} LIMIT 1"
            )))
            .bind(&ctx.user_id)
            .bind(ctx.workspace_id.as_deref())
            .bind(run)
            .fetch_optional(db)
            .await
            .map_err(sql)?
        } else {
            None
        };
        let Some(row) = found.and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
            return Ok(Err(
                json!({ "error": format!("Trajectory run {run} not found") }),
            ));
        };
        let root = row["rootSessionId"].as_str().unwrap_or_default();
        let shared: bool = sqlx::query_scalar(
            "SELECT coalesce(s.kind::text = 'room' OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id AND w.kind = 'shared'), false)
               FROM sessions s WHERE s.id = $1::uuid",
        )
        .bind(root)
        .fetch_optional(db)
        .await
        .map_err(sql)?
        .unwrap_or(false);
        if shared {
            return Ok(Err(
                json!({ "error": format!("Trajectory run {run} belongs to a shared space: it cannot be distilled into a personal skill") }),
            ));
        }
        let outcome = row["outcome"].as_str().unwrap_or_default();
        if outcome != "success" {
            return Ok(Err(
                json!({ "distilled": false, "message": format!("Trajectory outcome is '{outcome}', not 'success' — skipped.") }),
            ));
        }
        // B1 verdict gate. No evidence: fall back to the outcome.
        let (total, failing): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE NOT passed) FROM verification_evidence WHERE session_id = $1::uuid",
        )
        .bind(root)
        .fetch_one(db)
        .await
        .map_err(sql)?;
        if total > 0 && failing > 0 {
            return Ok(Err(
                json!({ "distilled": false, "message": "Trajectory session has failing verification evidence — skipped." }),
            ));
        }
        let (path, line) = (
            row["jsonlPath"].as_str().unwrap_or_default(),
            row["jsonlLine"].as_u64().unwrap_or(0),
        );
        let record = usize::try_from(line)
            .ok()
            .and_then(|l| read_trajectory_line(path, l));
        let Some(record) = record else {
            return Ok(Err(
                json!({ "error": format!("Could not read trajectory record from {path}:{line}") }),
            ));
        };
        let material = trajectory_material(&record);
        if material.is_empty() || record["contentOmitted"] == true {
            return Ok(Err(
                json!({ "error": "Trajectory record has no usable content" }),
            ));
        }
        Ok(Ok((material, format!("trajectory:{run}"))))
    }
}

impl ToolGroup for SkillDistill {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if name != "distill_skill" {
            return Ok(json!({ "error": format!("Tool 'skill-distill__{name}' not found") }));
        }
        block(async {
            if !is_uuid(&ctx.user_id) {
                return Err(failed("Agent context has no userId"));
            }
            let (material, source_ref) = match self.gather(args, ctx).await? {
                Ok(m) => m,
                Err(result) => return Ok(result),
            };
            let name = args.get("name").map(string_of).unwrap_or_default();
            let name = octipus_models::js::trim(&name);
            if name.chars().count() > 100 {
                return Ok(json!({ "error": "`name` is at most 100 characters" }));
            }
            let name = (!name.is_empty()).then(|| name.to_owned());
            distill_to_proposal(
                &self.state,
                (&material, &source_ref),
                name.as_deref(),
                &ctx.user_id,
                ctx.workspace_id.as_deref(),
                Content::of_session(&ctx.session_id),
            )
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "skill distillation failed");
                failed("The distillation failed.")
            })
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_distill_skill() {
        assert_eq!(PERMISSIONS[0].action, "distill");
    }
}
