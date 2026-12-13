//! A tool call through `BaseTool`'s registered `execute` and
//! `executeWithMiddleware` (src/tools/base-tool.ts): the credential boundary,
//! the required-parameter check, the permission check and approval route,
//! the `permission_granted` audit row, the action-recovery journal for a
//! mutation, the handler, and the run-log row of `tool:after`.
//!
//! Scope (plan item 3e-2). A [`Caller`] is a personal-workspace agent with no
//! execution environment; callers that need more are not served here:
//!
//! - space and room scope, flow labels and federation (`routeApprovalFor`'s
//!   space branch): a caller in a shared workspace is denied, as Node denies
//!   one without a space scope;
//! - execution environments (account authority, automatic approval, host
//!   services): the native route hands such installs to Node;
//! - grants that only Node can see (pipeline stage approvals, run permission
//!   profiles, companion goals and maintenance, dispatch receipts): an ASK
//!   they would have turned into `execute` stays ASK here, which refuses
//!   more, never less;
//! - an attended ASK of a pipeline caller (its run profile may grant or
//!   remember the call): refused with [`DispatchError::Failed`]; any other
//!   attended ASK waits for a person through [`crate::approval`];
//! - extension hooks (`tool:before`/`tool:after` subscribers other than the
//!   run log; the native route hands every install that may hold one to
//!   Node), module gates (no wave-1 group has one),
//!   egress coverage (no wave-1 group is in `UNJUDGED_EGRESS`) and metrics.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::permissions::{self, Level, Rules, Scope};
use crate::recovery::{self, ASK_NOT_NATIVE, Outcome};
use crate::{ToolContext, ToolError, ToolGroup, missing_required_params};

/// The fields of Node's `AgentContext` the dispatch reads.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub agent_id: String,
    pub user_id: String,
    /// Empty for API-driven calls (no session).
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub role: String,
    pub root: bool,
    /// `None`: Node's legacy fallback (only the root can be asked).
    pub attended: Option<bool>,
    /// `AgentTrigger` (`user`, `remote`, `listen`, …).
    pub trigger: String,
    pub metadata: Map<String, Value>,
}

/// What a dispatch throws in Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// `ToolNotExecutedError` (incl. `ToolPolicyRefusalError`): nothing ran.
    NotExecuted(String),
    /// `ApprovalBlockedError` (`code: approval_required`).
    ApprovalBlocked(String),
    /// `RecoveryReviewRequiredError`.
    RecoveryReview(String),
    /// Any other error.
    Failed(String),
}

impl DispatchError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::NotExecuted(m)
            | Self::ApprovalBlocked(m)
            | Self::RecoveryReview(m)
            | Self::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for DispatchError {}

impl From<ToolError> for DispatchError {
    fn from(e: ToolError) -> Self {
        match e {
            ToolError::NotExecuted(m) => Self::NotExecuted(m),
            ToolError::Failed(m) => Self::Failed(m),
        }
    }
}

/// `ApprovalRoute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Execute,
    AskHuman,
    Deny,
    Blocked,
}

/// `RoutedApproval`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    pub route: Route,
    pub level: Level,
    pub reason: Option<String>,
    pub source: Option<String>,
}

/// `canPromptHuman`.
fn can_prompt(caller: &Caller) -> bool {
    caller.attended.unwrap_or(caller.root)
}

/// `routeApproval` (approval-policy.ts) without `unattendedDenyActions`.
fn route_level(level: Level, attended: bool) -> (Route, Option<&'static str>) {
    match level {
        Level::Deny => (Route::Deny, Some("action is not allowed")),
        Level::Allow => (Route::Execute, None),
        Level::Ask if attended => (Route::AskHuman, None),
        Level::Ask => (
            Route::Blocked,
            Some(
                "Approval required, but this run has no approval channel. Configure a scoped permission before restarting the action.",
            ),
        ),
    }
}

/// `isSharedWorkspaceId`.
async fn shared_workspace(db: &PgPool, id: Option<&str>) -> Result<bool, sqlx::Error> {
    let Some(id) = id.filter(|i| crate::workspace_fs::is_real_user_id(i)) else {
        return Ok(false);
    };
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM workspaces WHERE id = $1::uuid LIMIT 1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(kind.as_deref() == Some("shared"))
}

/// `routeApprovalFor` for a caller outside a space (see the module docs).
///
/// # Errors
/// A database failure.
pub async fn route_approval(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    action: &str,
    level: Level,
    reason: Option<String>,
    source: Option<String>,
) -> Result<Routed, DispatchError> {
    if shared_workspace(db, caller.workspace_id.as_deref())
        .await
        .map_err(|e| DispatchError::Failed(e.to_string()))?
    {
        return Ok(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some("this agent has no space scope, so nothing may run in the space".into()),
            source: Some("space-role".into()),
        });
    }
    let (route, why) = route_level(level, can_prompt(caller));
    if caller.trigger == "remote" && route == Route::AskHuman {
        return Ok(Routed {
            route: Route::Deny,
            level: Level::Deny,
            reason: Some(format!(
                "{tool_id}.{action} needs an approval, and this turn was asked for from another install: a host member must run this"
            )),
            source: Some("space-role".into()),
        });
    }
    Ok(Routed {
        route,
        level,
        reason: reason.or_else(|| why.map(str::to_owned)),
        source,
    })
}

/// `assertNoCredentialTemplates`.
pub(crate) fn credential_template(v: &Value) -> bool {
    // `/\{\{\s*secret\s*:/i` or `/\$\{\s*vault\s*\./i` (ASCII case folding).
    fn text(s: &str) -> bool {
        let l = s.to_ascii_lowercase();
        let ws = |s: &str| {
            s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                .to_owned()
        };
        let hit = |open: &str, word: &str, close: char| {
            l.match_indices(open).any(|(i, _)| {
                ws(&l[i + open.len()..])
                    .strip_prefix(word)
                    .is_some_and(|r| ws(r).starts_with(close))
            })
        };
        hit("{{", "secret", ':') || hit("${", "vault", '.')
    }
    match v {
        Value::String(s) => text(s),
        Value::Array(a) => a.iter().any(credential_template),
        Value::Object(o) => o.iter().any(|(k, v)| text(k) || credential_template(v)),
        _ => false,
    }
}

pub const CREDENTIAL_REFUSAL: &str = "Vault interpolation is disabled in general tool arguments and persisted content. Policy credential-boundary blocks general interpolation. Use connections__list and connections__request (or connections__git_fetch/git_push) with a configured connection name; MCP credentials belong in operator-configured credentialConnection bindings. If no profile exists, report missing connection configuration rather than invalid credentials; do not put credential values in commands, files, URLs, plans or notes.";

/// `auditRepository.log`.
pub(crate) async fn audit(
    db: &PgPool,
    user: &str,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    session: Option<&str>,
    details: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
         VALUES ($1, $2::audit_action, $3, $4, $5::uuid, $6::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(session)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// The run log's `tool:after` subscriber (`toolCallEvent`): one row per
/// dispatch of a session (argument names only). Never fails the call.
async fn run_log(
    db: &PgPool,
    caller: &Caller,
    subject: &str,
    status: &str,
    duration_ms: u128,
    args: &Map<String, Value>,
) {
    if !crate::workspace_fs::is_real_user_id(&caller.session_id) {
        return;
    }
    let payload = json!({ "status": status, "durationMs": duration_ms, "role": caller.role, "args": args.keys().collect::<Vec<_>>() });
    let inserted = sqlx::query(
        "INSERT INTO run_events (run_id, subject, subject_id, parent_subject_id, event, payload)
         VALUES ($1::uuid, 'tool', $2, NULL, 'tool_call', $3::jsonb)",
    )
    .bind(&caller.session_id)
    .bind(subject)
    .bind(payload.to_string())
    .execute(db)
    .await;
    if let Err(err) = inserted {
        tracing::error!(%err, "run-log append failed — continuing (the log is an aid, not the critical path)");
    }
}

fn failed(e: &sqlx::Error) -> DispatchError {
    DispatchError::Failed(e.to_string())
}

/// A permission check of this call.
async fn checked(
    db: &PgPool,
    rules: &Rules,
    caller: &Caller,
    group: &dyn ToolGroup,
    action: &str,
    args: &Map<String, Value>,
    revalidate: bool,
) -> Result<permissions::Check, DispatchError> {
    let scope = Scope {
        user_id: caller.user_id.clone(),
        session_id: caller.session_id.clone(),
        workspace_id: caller.workspace_id.clone(),
    };
    let manifest = group.permissions().iter().find(|p| p.action == action);
    permissions::check(
        db,
        rules,
        &scope,
        group.id(),
        action,
        args,
        manifest,
        revalidate,
    )
    .await
    .map_err(DispatchError::Failed)
}

/// Run the handler on the blocking pool (file I/O is synchronous).
async fn run_handler(
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let (group, args, ctx, name) = (
        Arc::clone(group),
        args.clone(),
        ctx.clone(),
        name.to_owned(),
    );
    tokio::task::spawn_blocking(move || group.run(&name, &args, &ctx))
        .await
        .unwrap_or_else(|e| Err(ToolError::Failed(e.to_string())))
}

/// One call of `<group>__<name>`: Node's registered `execute`. An attended
/// ASK blocks until the person answers the `permission_requests` row.
///
/// An unknown name and missing required arguments answer `Ok({ error })`,
/// as in Node; everything Node throws is a [`DispatchError`].
///
/// # Errors
/// See [`DispatchError`].
#[allow(clippy::too_many_lines)] // Node's middleware steps, in Node's order
pub async fn dispatch(
    db: &PgPool,
    rules: &Rules,
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: &Map<String, Value>,
    caller: &Caller,
    ctx: &ToolContext,
) -> Result<Value, DispatchError> {
    let Some(handler) = group.handlers().iter().find(|h| h.name == name) else {
        return Ok(json!({ "error": format!("Tool '{}__{name}' not found", group.id()) }));
    };
    if credential_template(&Value::Object(args.clone())) {
        return Err(DispatchError::NotExecuted(CREDENTIAL_REFUSAL.into()));
    }
    if let Some(off) = group.capability_off(handler) {
        return Ok(json!({ "error": off }));
    }
    let missing = missing_required_params(&handler.parameters, args);
    if !missing.is_empty() {
        tracing::warn!(
            tool_id = group.id(),
            tool = name,
            ?missing,
            "Tool call missing required parameters"
        );
        let s = if missing.len() > 1 { "s" } else { "" };
        return Ok(
            json!({ "error": format!("Missing required parameter{s}: {}", missing.join(", ")) }),
        );
    }
    let (id, action) = (group.id(), group.permission_action(handler, args));
    let check = checked(db, rules, caller, group.as_ref(), action, args, false).await?;
    let decision = route_approval(
        db,
        caller,
        id,
        action,
        check.level,
        check.reason,
        check.source,
    )
    .await?;
    if decision.route == Route::Deny {
        return Err(DispatchError::NotExecuted(format!(
            "Permission denied for {id}.{action}: {}",
            decision.reason.as_deref().unwrap_or("undefined")
        )));
    }
    let mut approved = None;
    if decision.level == Level::Ask && decision.route != Route::Execute {
        if decision.route == Route::Blocked {
            return Err(DispatchError::ApprovalBlocked(format!(
                "{id}.{action}: {}",
                decision.reason.as_deref().unwrap_or("undefined")
            )));
        }
        if !crate::approval::promptable(caller) {
            return Err(DispatchError::Failed(ASK_NOT_NATIVE.into()));
        }
        let request_id =
            crate::approval::request(db, caller, id, action, &Value::Object(args.clone()), name)
                .await?;
        if !crate::approval::wait(db, &request_id).await {
            return Err(DispatchError::Failed(format!(
                "Approval was not granted for {id}.{action}"
            )));
        }
        let current = checked(db, rules, caller, group.as_ref(), action, args, true).await?;
        if current.level == Level::Deny {
            return Err(DispatchError::Failed(
                "Permission was revoked while awaiting approval".into(),
            ));
        }
        approved = Some(format!("approval:{request_id}"));
    }
    let source = approved
        .or(decision.source)
        .unwrap_or_else(|| "policy".into());
    let ctx = &ToolContext {
        authorization_source: Some(source.clone()),
        ..ctx.clone()
    };
    let session = Some(caller.session_id.as_str())
        .filter(|s| s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
    audit(
        db,
        &caller.user_id,
        "permission_granted",
        "tool",
        &format!("{id}.{action}"),
        session,
        &json!({ "authorizationSource": source, "agentId": caller.agent_id, "action": action, "toolId": id }),
    )
    .await
    .map_err(|e| failed(&e))?;

    let start = Instant::now();
    // Node's `try` around the execution: a refused recovery review is an
    // outcome `tool:after` (the run log) sees too.
    let outcome = async {
        if recovery::is_read_only_action(action) {
            return run_handler(group, name, args, ctx).await.map_err(DispatchError::from);
        }
        let started = recovery::begin(db, caller, id, &format!("{id}__{name}"), args).await?;
        // `beforeExecute`: the permission must still hold now the lock is ours;
        // an ASK stays authorized by the person's approval (`askStillAuthorized`).
        let recheck = checked(db, rules, caller, group.as_ref(), action, args, true).await;
        match recheck {
            Ok(c)
                if c.level == Level::Allow
                    || (c.level == Level::Ask && source.starts_with("approval:")) =>
            {
                let result = run_handler(group, name, args, ctx).await;
                let status = match &result {
                    Ok(v) if recovery::uncertain_result(group.id(), v) => Outcome::Uncertain,
                    Ok(_) => Outcome::Completed,
                    Err(ToolError::NotExecuted(_)) => Outcome::NotExecuted,
                    Err(ToolError::Failed(_)) => Outcome::Uncertain,
                };
                recovery::finish(db, caller, &started, status).await;
                result.map_err(DispatchError::from)
            }
            other => {
                recovery::finish(db, caller, &started, Outcome::NotExecuted).await;
                Err(other.err().unwrap_or_else(|| {
                    DispatchError::Failed("Permission changed before tool execution; obtain action authorization again.".into())
                }))
            }
        }
    }
    .await;
    let status = if outcome.is_ok() { "success" } else { "error" };
    run_log(
        db,
        caller,
        &format!("{id}__{name}"),
        status,
        start.elapsed().as_millis(),
        args,
    )
    .await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_templates_are_found_anywhere() {
        for s in [
            "{{ secret:x}}",
            "a{{SECRET :y}}",
            "${ vault.k }",
            "${VAULT .k}",
        ] {
            assert!(credential_template(&json!({"a": [s]})), "{s}");
        }
        assert!(credential_template(&json!({"{{secret:k}}": 1})));
        for s in ["{{secrets}}", "${vaults.k}", "secret: x", "{ {secret:"] {
            assert!(!credential_template(&json!({"a": s})), "{s}");
        }
    }

    #[test]
    fn route_level_is_node_route_approval() {
        assert_eq!(route_level(Level::Deny, true).0, Route::Deny);
        assert_eq!(route_level(Level::Allow, false).0, Route::Execute);
        assert_eq!(route_level(Level::Ask, true).0, Route::AskHuman);
        assert_eq!(route_level(Level::Ask, false).0, Route::Blocked);
    }
}
