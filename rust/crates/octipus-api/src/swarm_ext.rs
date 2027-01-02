//! What `spawn_child` needs beyond the library's gates, ported from Node's
//! `swarm-tool.ts` (`parsePlan`, the resume-key rule), `spawner.ts`
//! (`planToolGaps`, `childResumeKey`, `prepareWorktree`'s session reads) and
//! the production [`RouteHost`] the lane routing asks about this install.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use octipus_agent::service::compose::CatalogTool;
use octipus_agent::swarm::{RouteHost, ScopeContext, SpaceRole, ToolScope, child_tools};
use octipus_models::BreakerStatus;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;

/// `MAX_PLAN_STEPS`.
const MAX_PLAN_STEPS: usize = 50;

/// `PlanStep`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanStep {
    pub action: String,
    pub tool: Option<String>,
    pub expect: Option<String>,
}

/// `parsePlan`: absent or `null` is no plan; a malformed array is refused.
///
/// # Errors
/// Node's message for the first invalid step.
pub(crate) fn parse_plan(raw: Option<&Value>) -> Result<Vec<PlanStep>, String> {
    let steps = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("plan must be an array of steps".into()),
    };
    if steps.len() > MAX_PLAN_STEPS {
        return Err(format!(
            "plan has {} steps; max is {MAX_PLAN_STEPS}",
            steps.len()
        ));
    }
    let text = |o: &Value, k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| match s {
            Value::String(a) if !a.trim().is_empty() => Ok(PlanStep {
                action: a.trim().to_owned(),
                tool: None,
                expect: None,
            }),
            Value::String(_) => Err(format!(
                "plan[{i}] must be a non-empty string or an object with \"action\""
            )),
            Value::Object(_) => Ok(PlanStep {
                action: text(s, "action").ok_or_else(|| {
                    format!("plan[{i}].action is required and must be a non-empty string")
                })?,
                tool: text(s, "tool"),
                expect: text(s, "expect"),
            }),
            _ => Err(format!("plan[{i}] must be an object")),
        })
        .collect()
}

/// `planToolGaps`: the named tools the child lacks, and whether every
/// tool-bearing step names one (nothing the plan wants is possible).
pub(crate) fn plan_tool_gaps(plan: &[PlanStep], available: &[String]) -> (Vec<String>, bool) {
    let with_tool: Vec<&str> = plan.iter().filter_map(|s| s.tool.as_deref()).collect();
    let missing: Vec<&str> = with_tool
        .iter()
        .copied()
        .filter(|t| !available.iter().any(|a| a == t))
        .collect();
    let mut names: Vec<String> = Vec::new();
    for m in &missing {
        if !names.iter().any(|n| n == m) {
            names.push((*m).to_owned());
        }
    }
    (
        names,
        !with_tool.is_empty() && missing.len() == with_tool.len(),
    )
}

/// The plan's checklist as `composeChildMessage` renders it.
pub(crate) fn render_plan(plan: &[PlanStep], available: &[String]) -> String {
    let steps: Vec<String> = plan
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let tool = match s.tool.as_deref() {
                Some(t) if available.iter().any(|a| a == t) => format!(" [tool: {t}]"),
                Some(t) => format!(
                    " [tool: {t} — NOT available to you; use the tools you have for this step]"
                ),
                None => String::new(),
            };
            let expect = s
                .expect
                .as_deref()
                .map(|e| format!(" → expect: {e}"))
                .unwrap_or_default();
            format!("{}. {}{tool}{expect}", i + 1, s.action)
        })
        .collect();
    format!(
        "EXECUTION PLAN — run these steps IN ORDER. Do not deviate, reorder, or add steps. Use the named tool at each step where one is given.\n{}\nIf a step fails, STOP and report which step number failed and why — do not improvise a workaround.",
        steps.join("\n")
    )
}

/// `RESUME_KEY_PATTERN`: 1-200 of `[A-Za-z0-9._:-]`.
pub(crate) fn valid_resume_key(k: &str) -> bool {
    (1..=200).contains(&k.len())
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// `childResumeKey`: `<parent scope>><child role>:<task id>`. A keyed parent
/// scopes by its own key, a root by its role; any other parent has no stable
/// identity, so its child starts cold.
pub(crate) fn child_resume_key(
    parent_key: Option<&str>,
    parent_is_root: bool,
    parent_role: &str,
    child_role: &str,
    task_id: &str,
) -> Option<String> {
    match parent_key.filter(|k| !k.is_empty()) {
        Some(k) => Some(format!("{k}>{child_role}:{task_id}")),
        None if parent_is_root => Some(format!("{parent_role}>{child_role}:{task_id}")),
        None => None,
    }
}

/// A child's tools after the policy filters (`childTools`): within what
/// `parent` holds (`None`: no limit), without file changes in plan mode or
/// for a role that cannot write, without a space's personal-only tools.
pub(crate) fn scoped_tools(
    tools: Vec<CatalogTool>,
    parent: Option<&HashSet<String>>,
    ctx: ScopeContext<'_>,
) -> Vec<CatalogTool> {
    struct Scoped(ToolScope, CatalogTool);
    impl AsRef<ToolScope> for Scoped {
        fn as_ref(&self) -> &ToolScope {
            &self.0
        }
    }
    let key = |t: &ToolScope| t.tool_id.clone().unwrap_or_else(|| t.name.clone());
    let all: Vec<Scoped> = tools
        .into_iter()
        .map(|t| {
            let scope = ToolScope {
                name: t.name.clone(),
                tool_id: t.tool_id.clone(),
                read_only: t.read_only,
                ..ToolScope::default()
            };
            Scoped(scope, t)
        })
        .collect();
    let allowed = parent
        .cloned()
        .unwrap_or_else(|| all.iter().map(|s| key(&s.0)).collect());
    child_tools(&allowed, all, ctx)
        .into_iter()
        .map(|s| s.1)
        .collect()
}

/// The caller's role in the shared space of `workspace`, if it is one
/// (`parentContext.space.role`).
pub(crate) async fn space_role(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
) -> Option<SpaceRole> {
    let role: Option<String> = sqlx::query_scalar(
        "SELECT m.role FROM workspace_members m JOIN workspaces w ON w.id = m.workspace_id
         WHERE w.kind = 'shared' AND m.workspace_id::text = $1 AND m.user_id::text = $2 LIMIT 1",
    )
    .bind(workspace?)
    .bind(user)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();
    Some(match role?.as_str() {
        "owner" => SpaceRole::Owner,
        "editor" => SpaceRole::Editor,
        "commenter" => SpaceRole::Commenter,
        "viewer" => SpaceRole::Viewer,
        // Anything else reads as the least role: writes stay withheld.
        _ => SpaceRole::Guest,
    })
}

/// `session.context.planMode === true`.
pub(crate) async fn plan_mode(db: &PgPool, session: &str) -> Result<bool, String> {
    sqlx::query_scalar::<_, Option<bool>>(
        "SELECT (context->'planMode') = 'true'::jsonb FROM sessions WHERE id::text = $1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .map(|row| row.flatten().unwrap_or(false))
    .map_err(|e| e.to_string())
}

/// `devProjectPathForSession`: the project of a dev-mode session.
pub(crate) async fn dev_project(db: &PgPool, session: &str) -> Option<PathBuf> {
    let path: Option<String> = sqlx::query_scalar(
        "SELECT context->>'projectPath' FROM sessions
         WHERE id::text = $1 AND (context->'devMode') = 'true'::jsonb",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten();
    path.filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// The routing questions of [`octipus_agent::swarm::resolve_child_model`]
/// answered by this install.
pub(crate) struct ApiRouteHost {
    state: Arc<AppState>,
    /// `getTopicConfig(lane).executorModel`, read once per spawn.
    executors: HashMap<String, String>,
}

impl ApiRouteHost {
    pub(crate) async fn load(state: &Arc<AppState>, db: &PgPool) -> Self {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT topic, executor_model FROM topics_config
             WHERE coalesce(executor_model, '') <> ''",
        )
        .fetch_all(db)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "Topic executors unreadable; children route to lane primaries");
            Vec::new()
        });
        Self {
            state: Arc::clone(state),
            executors: rows.into_iter().collect(),
        }
    }
}

impl RouteHost for ApiRouteHost {
    // The tool's name stands for its binary: `cli_installed` resolves it.
    fn cli_binary(&self, model_id: &str) -> Option<String> {
        octipus_tools::cli_agent::worker::cli_tool_for(model_id).map(|t| t.name.to_owned())
    }

    fn cli_space_mode(&self, model_id: &str) -> bool {
        octipus_tools::cli_agent::worker::cli_tool_for(model_id).is_some_and(|t| {
            octipus_tools::cli_agent::args::assert_cli_space_mode(t.adapter).is_ok()
        })
    }

    fn cli_installed<'a>(&'a self, tool: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            match crate::routes::settings::ctx(&self.state).await {
                Ok(ctx) => crate::routes::onboarding::summary::cli_binary(&ctx, tool)
                    .await
                    .is_some(),
                // Fails open, as Node's check does on an unreadable install.
                Err(_) => true,
            }
        })
    }

    // ponytail: only the OpenAI-compatible surface feeds this registry; the
    // agent path's provider calls record nothing, so a lane opens only on
    // that traffic. Share one registry via AppState to cover agent calls too.
    fn breaker(&self, key: &str) -> Option<BreakerStatus> {
        crate::routes::openai_compat::breaker_status(key)
    }

    // No extension models exist in this backend (the registry's extension
    // map is never filled, `listExtensionModels` is empty), so no row has
    // an extension provider key.
    fn extension_provider_key(&self, _name: &str) -> Option<String> {
        None
    }

    fn executor_model(&self, lane: &str) -> Option<String> {
        self.executors.get(lane).cloned()
    }
}

/// `FORK_REFUSAL`: what a fork's inherited parent-bound handler answers.
pub(crate) const FORK_REFUSAL: &str = "This is a fork: it does the one task it was given with its tools and cannot delegate, collect or steer children, submit plans or use the conversation's own meta-tools. Do the task directly and put the result in your reply.";

/// `forkAllowed`: never a child meant to be independent of its parent: a
/// reviewer, the verify lane or a maintenance review.
pub(crate) fn fork_allowed(role: &str, topic: &str, maintenance_review: bool) -> bool {
    !maintenance_review && role != "review" && topic != "verify"
}

/// `forkTaskMessage`: the fork's one new message.
pub(crate) fn fork_task_message(brief: &str, shape: &str, max_tokens: f64) -> String {
    let tokens = if max_tokens > 0.0 {
        format!(
            ", at most about {} tokens",
            octipus_agent::classifier::js_number(max_tokens)
        )
    } else {
        String::new()
    };
    format!(
        "SYSTEM: You are now a FORK of this conversation, started to do one task while the conversation continues without you. Everything above is context you already have; do not redo work it shows as done. Do ONLY this task with your tools, then reply with the result — your reply goes back to the conversation, not to the user: Return it as {shape}{tokens}.\n\n{brief}"
    )
}

/// `forkRefusedTools`: the inherited handlers bound to the parent run, those
/// with no tool group that are not one of the process-wide tools every worker
/// registers.
pub(crate) fn fork_refused(names: &[String], globals: &HashSet<&str>) -> Vec<String> {
    // What the swarm executor serves for the turn itself, whether or not the
    // catalog lists it; group tools (`filesystem__*`, `shell__*`) are not
    // bound to the parent and stay.
    const PARENT_BOUND: [&str; 6] = [
        "spawn_child",
        "collect_children",
        "steer_child",
        "remember_this",
        "get_work_plan",
        "update_work_plan",
    ];
    names
        .iter()
        .filter(|n| {
            !globals.contains(n.as_str())
                && (PARENT_BOUND.contains(&n.as_str())
                    || crate::root_tools::SERVED.contains(&n.as_str())
                    || crate::pipeline_tools::TOOLS.contains(&n.as_str())
                    || octipus_agent::service::compose::catalog_tool(n)
                        .is_some_and(|t| t.tool_id.is_none()))
        })
        .cloned()
        .collect()
}

/// `session.context.companionMaintenance`: the session reviews a change, so
/// its children must stay independent of it.
pub(crate) async fn maintenance_review(db: &PgPool, session: &str) -> bool {
    sqlx::query_scalar::<_, Option<bool>>(
        "SELECT (context->'companionMaintenance') NOT IN ('null'::jsonb, 'false'::jsonb) FROM sessions WHERE id::text = $1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn plans_parse_and_gap_like_node() {
        assert!(parse_plan(Some(&json!("x"))).is_err());
        assert!(parse_plan(Some(&json!([{"tool": "t"}]))).is_err());
        assert!(parse_plan(Some(&json!([]))).unwrap().is_empty());
        let plan = parse_plan(Some(
            &json!(["a", {"action": " b ", "tool": "t1", "expect": "e"}]),
        ))
        .unwrap();
        assert_eq!(plan[1].tool.as_deref(), Some("t1"));
        assert_eq!(plan_tool_gaps(&plan, &[]), (vec!["t1".to_owned()], true));
        assert_eq!(plan_tool_gaps(&plan, &["t1".to_owned()]), (vec![], false));
        assert!(render_plan(&plan, &[]).contains("2. b [tool: t1 — NOT available"));
    }

    #[test]
    fn resume_keys_scope_by_parent() {
        assert!(valid_resume_key("a.b:c-1_") && !valid_resume_key("a b") && !valid_resume_key(""));
        let key = |k, root| child_resume_key(k, root, "general", "coding", "t1");
        assert_eq!(key(None, true).as_deref(), Some("general>coding:t1"));
        assert_eq!(key(Some("p"), false).as_deref(), Some("p>coding:t1"));
        assert_eq!(key(None, false), None);
    }

    #[test]
    fn plan_mode_and_parent_scope_filter_tools() {
        let tool = |name: &str, id: Option<&str>| CatalogTool {
            name: name.to_owned(),
            tool_id: id.map(str::to_owned),
            ..CatalogTool::default()
        };
        let tools = || {
            vec![
                tool("filesystem__write_file", Some("filesystem")),
                tool("web_fetch", Some("web")),
            ]
        };
        let names = |v: Vec<CatalogTool>| v.into_iter().map(|t| t.name).collect::<Vec<_>>();
        let plan = ScopeContext {
            plan_mode: true,
            ..ScopeContext::default()
        };
        assert_eq!(names(scoped_tools(tools(), None, plan)), ["web_fetch"]);
        let parent = HashSet::from(["filesystem".to_owned()]);
        let open = ScopeContext::default();
        assert_eq!(
            names(scoped_tools(tools(), Some(&parent), open)),
            ["filesystem__write_file"]
        );
    }

    #[test]
    fn forks_refuse_parent_bound_tools_and_independent_children() {
        assert!(fork_allowed("coding", "build", false));
        assert!(!fork_allowed("review", "build", false));
        assert!(!fork_allowed("coding", "verify", false));
        assert!(!fork_allowed("coding", "build", true));
        let m = fork_task_message("do it", "summary", 2000.0);
        assert!(m.starts_with("SYSTEM: You are now a FORK"));
        assert!(m.ends_with("Return it as summary, at most about 2000 tokens.\n\ndo it"));
        let names = [
            "spawn_child".to_owned(),
            "list_tools".to_owned(),
            "filesystem__read_file".to_owned(),
            "shell__run".to_owned(),
        ];
        let globals = HashSet::from(["list_tools"]);
        assert_eq!(fork_refused(&names, &globals), ["spawn_child"]);
    }
}
