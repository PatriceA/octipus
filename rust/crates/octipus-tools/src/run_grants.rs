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
