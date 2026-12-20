//! The database side of a pipeline caller's grants
//! (src/security/pipeline-permissions.ts `runPermissionProfile`,
//! `rememberRunDecision`; approved-calls.ts `isApprovedCall`;
//! pipeline-repository.ts `appendRunMetadata`). The pure checks are in
//! [`crate::run_profile`].
//!
//! Every lookup fails closed: a pipeline that cannot be read grants nothing
//! ("not knowing means asking, never executing").

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::middleware::Caller;
use crate::run_profile::{
    Call, ExecutionScope, FlowLabel, GrantCheck, PermissionProfile, call_fingerprint, grants_allow,
    routed_tool_name, stage_scope_of,
};

/// A live pipeline the caller is a stage of, with its approved profile.
#[derive(Debug, Clone)]
pub struct Run {
    pub pipeline_id: String,
    pub metadata: Map<String, Value>,
    pub profile: PermissionProfile,
}

/// `user_id`, `session_id`, `workspace_id`, `status`, `metadata` as text.
type PipelineRow = (
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

/// The caller's live pipeline row (same user, session and workspace,
/// running or awaiting approval).
async fn live_pipeline(db: &PgPool, caller: &Caller, id: &str) -> Option<Map<String, Value>> {
    if !crate::workspace_fs::is_real_user_id(id) {
        return None;
    }
    let row: Option<PipelineRow> = sqlx::query_as(
        "SELECT user_id::text, session_id::text, workspace_id::text, status::text, metadata::text
             FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(|err| {
        tracing::warn!(%err, pipeline_id = id, "Pipeline approval lookup failed; asking instead");
    })
    .ok()
    .flatten();
    let (user, session, workspace, status, metadata) = row?;
    (user == caller.user_id
        && session.as_deref() == Some(caller.session_id.as_str())
        && workspace == caller.workspace_id
        && (status == "running" || status == "awaiting_approval"))
        .then(|| match metadata.map(|m| serde_json::from_str(&m)) {
            Some(Ok(Value::Object(m))) => m,
            _ => Map::new(),
        })
}

/// `runPermissionProfile(caller)`. A companion-goal pipeline
/// (`metadata.companionGoalId`) holds only while the session still carries
/// that goal's delegated profile and the pipeline was bound to exactly it.
pub async fn run_permission_profile(db: &PgPool, caller: &Caller) -> Option<Run> {
    let id = caller.metadata.get("pipelineId")?.as_str()?;
    if caller.root {
        return None;
    }
    let metadata = live_pipeline(db, caller, id).await?;
    let stored = metadata.get("permissionProfile")?;
    if let Some(goal) = metadata
        .get("companionGoalId")
        .filter(|g| !matches!(g, Value::Null | Value::Bool(false)) && g.as_str() != Some(""))
    {
        let delegated = crate::companion::goal_profile(db, caller).await?;
        // Node compares `JSON.stringify` texts, but the stored profile comes
        // back from jsonb in jsonb key order, so Node never matches (see the
        // C1bc-rest handoff); compare the values instead.
        if goal.as_str() != Some(delegated.goal_id.as_str())
            || stored.get("profile") != serde_json::to_value(&delegated.profile).ok().as_ref()
        {
            return None;
        }
    }
    let profile = PermissionProfile::parse(stored.get("profile")?)?;
    if stored.get("approvedBy").and_then(Value::as_str) != Some(caller.user_id.as_str())
        || stored.get("repoPath").and_then(Value::as_str) != Some(profile.repo_path.as_str())
    {
        return None;
    }
    // A run approval covers framework-linked stage children too; a legacy
    // call approval stays bound to a stage worker's own attempt.
    let bound = match profile.execution_scope {
        ExecutionScope::Run => "nodeKey",
        ExecutionScope::Commands => "attemptId",
    };
    caller.metadata.get(bound)?.as_str()?;
    Some(Run {
        pipeline_id: id.to_owned(),
        metadata,
        profile,
    })
}

/// The session's persisted flow label (`getFlowLabel` after
/// `loadFlowLabel`): a taint is set when the stored label names its source.
pub async fn stored_flow_label(db: &PgPool, session_id: &str) -> FlowLabel {
    if !crate::workspace_fs::is_real_user_id(session_id) {
        return FlowLabel::default();
    }
    let stored: Option<Option<String>> = sqlx::query_scalar(
        "SELECT flow_label::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(session_id)
    .fetch_optional(db)
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err, session_id, "Flow label lookup failed; treating every taint as set");
        Some(Some(
            r#"{"secret":"unknown","private":"unknown","suspicious":"unknown"}"#.to_owned(),
        ))
    });
    let label: Value = stored
        .flatten()
        .and_then(|l| serde_json::from_str(&l).ok())
        .unwrap_or(Value::Null);
    let set = |k: &str| {
        label
            .get(k)
            .is_some_and(|v| v.is_string() || v == &Value::Bool(true))
    };
    FlowLabel {
        secret: set("secret"),
        private: set("private"),
        suspicious: set("suspicious"),
    }
}

/// `isApprovedCall(caller, call, { requireFlowConsent })`. `scoped_args` are
/// `effectiveProfileCall`'s arguments.
pub async fn is_approved_call(
    db: &PgPool,
    caller: &Caller,
    call: &Call,
    scoped_args: &Map<String, Value>,
    require_flow_consent: bool,
) -> bool {
    let Some(scope) = stage_scope_of(Some(&caller.metadata)) else {
        return false;
    };
    if caller.session_id.is_empty() || call.args.is_none() || call.tool_name.is_none() {
        return false;
    }
    let Some(metadata) = live_pipeline(db, caller, &scope.pipeline_id).await else {
        return false;
    };
    let Some(Value::Array(grants)) = metadata.get("approvedCalls") else {
        return false;
    };
    let approved_by_caller = metadata
        .get("permissionProfile")
        .and_then(|p| p.get("approvedBy"))
        .and_then(Value::as_str)
        == Some(caller.user_id.as_str());
    let label = stored_flow_label(db, &caller.session_id).await;
    grants_allow(
        grants,
        call,
        scoped_args,
        &GrantCheck {
            scope: &scope,
            label,
            require_flow_consent,
            profile_approved_by_caller: approved_by_caller,
        },
    )
}

/// `pipelineRepository.appendRunMetadata(id, key, entry)`.
///
/// # Errors
/// A database failure.
pub async fn append_run_metadata(
    db: &PgPool,
    pipeline_id: &str,
    key: &str,
    entry: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), ARRAY[$2::text],
           COALESCE(metadata->$2, '[]'::jsonb) || $3::jsonb), updated_at = now()
         WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .bind(key)
    .bind(Value::Array(vec![entry.clone()]).to_string())
    .execute(db)
    .await
    .map(|_| ())
}

/// `rememberRunDecision(caller, call, undefined, approvalId)`: a call a
/// person approved in a run whose profile remembers decisions becomes a
/// run-wide grant (`nodeKey: '*'`) of the exact effective arguments, with
/// the flow consent stored on the approval row.
pub async fn remember_run_decision(
    db: &PgPool,
    caller: &Caller,
    call: &Call,
    scoped_args: &Map<String, Value>,
    approval_id: &str,
) {
    let Some(run) = run_permission_profile(db, caller).await else {
        return;
    };
    if !run.profile.remember_decisions || call.args.is_none() {
        return;
    }
    let Some(name) = routed_tool_name(&call.tool_id, &call.action, call.tool_name.as_deref())
    else {
        return;
    };
    let consent = approved_flow_consent(db, caller, approval_id).await;
    let mut grant = json!({
        "toolId": call.tool_id, "toolName": name, "action": call.action,
        "fingerprint": call_fingerprint(&call.tool_id, &call.action, name, scoped_args),
        "nodeKey": "*", "hostServices": caller.metadata.get("hostServices") == Some(&Value::Bool(true)),
    });
    if let Some(c) = consent {
        grant["flowConsent"] = c;
    }
    if let Err(err) = append_run_metadata(db, &run.pipeline_id, "approvedCalls", &grant).await {
        tracing::warn!(%err, pipeline_id = run.pipeline_id, "Could not remember the run decision");
    }
}

/// `getApprovedFlowConsent(id, scope)`: the consent an approved request of
/// this caller recorded.
pub(crate) async fn approved_flow_consent(db: &PgPool, caller: &Caller, id: &str) -> Option<Value> {
    let consent: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (context->'flowConsent')::text FROM permission_requests
         WHERE id = $1::uuid AND user_id = $2::uuid AND status = 'approved'
           AND COALESCE(session_id::text, '') = $3
           AND workspace_id IS NOT DISTINCT FROM $4::uuid",
    )
    .bind(id)
    .bind(&caller.user_id)
    .bind(&caller.session_id)
    .bind(caller.workspace_id.as_deref())
    .fetch_optional(db)
    .await
    .ok()
    .flatten();
    let consent: Option<Value> = consent
        .flatten()
        .and_then(|c| serde_json::from_str(&c).ok());
    consent.filter(|c| {
        ["secret", "private", "suspicious"]
            .iter()
            .all(|k| c.get(k).is_some_and(Value::is_boolean))
    })
}

/// Known issue #5: whether a call reaches outside the workspace (a push,
/// opening or commenting on an issue or PR, an external message). Shell
/// commands count when they run such a CLI.
#[must_use]
pub fn outward_action(tool_id: &str, action: &str, args: Option<&Map<String, Value>>) -> bool {
    static OUTWARD: std::sync::LazyLock<Option<regress::Regex>> = std::sync::LazyLock::new(|| {
        regress::Regex::new(
            r"\bgit\s+(?:-C\s+\S+\s+)?push\b|\bgh\s+(?:pr|issue|release|repo|gist)\s+(?:create|comment|merge|edit|close|reopen|review|delete|fork)\b|\bgh\s+api\b[^\n]*(?:-X|--method)\s*['\x22]?(?:POST|PATCH|PUT|DELETE)|\bglab\s+(?:mr|issue|release)\s+(?:create|note|merge|update|close)\b|\bcurl\b[^\n]*(?:-X|--request)\s*['\x22]?(?:POST|PATCH|PUT|DELETE)",
        )
        .ok()
    });
    match tool_id {
        "git" => action == "push",
        "github" => action != "read",
        "messaging" | "mail" | "microsoft365" | "google-workspace" => action == "send",
        "shell" => args
            .and_then(|a| a.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| OUTWARD.as_ref().is_none_or(|re| re.find(c).is_some())),
        _ => false,
    }
}

/// Known issue #5: while an item of the caller's pipeline has an unanswered
/// question, an outward action for that item (or, when the call names no
/// item, for any item of the run) is refused. The question may decide
/// whether the action is wanted at all. The root agent, acting for the
/// user, is not held. A lookup that fails refuses (fail closed).
pub async fn open_question_refusal(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    action: &str,
    args: Option<&Map<String, Value>>,
) -> Option<String> {
    if caller.root || !outward_action(tool_id, action, args) {
        return None;
    }
    let pipeline = caller.metadata.get("pipelineId").and_then(Value::as_str);
    let item = caller.metadata.get("itemId").and_then(Value::as_str);
    let rows: Result<Vec<(String, String)>, sqlx::Error> = sqlx::query_as(
        "SELECT id::text, COALESCE(metadata, '{}'::jsonb)::text FROM pipelines
          WHERE user_id::text = $1 AND status IN ('running', 'awaiting_approval')
            AND (($2::text IS NOT NULL AND id::text = $2) OR ($2::text IS NULL AND session_id::text = $3))",
    )
    .bind(&caller.user_id)
    .bind(pipeline)
    .bind(&caller.session_id)
    .fetch_all(db)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(%err, "Open-question lookup failed; refusing the outward action");
            return Some(format!(
                "{tool_id}.{action} reaches outside the workspace and the run's open questions could not be checked. Not executed."
            ));
        }
    };
    for (id, meta) in rows {
        let meta: Value = serde_json::from_str(&meta).unwrap_or(Value::Null);
        let mut open: Vec<&Value> = meta["openDecisions"]
            .as_object()
            .map(|m| m.values().collect())
            .unwrap_or_default();
        if meta["pendingDecision"].is_object() {
            open.push(&meta["pendingDecision"]);
        }
        let blocking = open
            .into_iter()
            .find(|d| item.is_none_or(|i| d["itemId"] == i || d["blockedItemId"] == i));
        if let Some(d) = blocking {
            return Some(format!(
                "plan item {} of pipeline {id} has an unanswered question (\"{}\"). Outward actions (push, PR, issue, external message) for it wait until the user answers. Not executed.",
                d["itemId"].as_str().unwrap_or("?"),
                d["question"].as_str().unwrap_or("")
            ));
        }
    }
    None
}
