//! The root agent's own meta-tools that are not swarm tools
//! (src/core/agent/meta-tools.ts, work-plan-tools.ts): `remember_this`,
//! which promotes one quoted fact about the owner into long-term memory
//! through the memory judge, and `get_work_plan` / `update_work_plan`, the
//! session's visible work plan.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use octipus_agent::work_plan::{
    PlanKind, StepStatus, WorkPlanState, parse_work_plan_input, revise_work_plan,
};
use octipus_memory::background::BackgroundCall;
use octipus_memory::extractor::{
    CandidateFact, ExtractorInput, MEMORY_KINDS, OwnerTurn, extract_facts_from_owner,
};
use octipus_memory::judge::{JudgeAction, JudgeContext, JudgeModels, judge_and_apply};
use octipus_memory::owner_messages::{load_recent_owner_messages, verify_owner_quotes};
use octipus_memory::quote_basis::{Verified, check_quote_basis};
use octipus_memory::repository::ScoredMemory;
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, UsageCall, is_plugin_model_name};
use octipus_models::{Usage, UsageOptions};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::swarm_host::Caller;

/// `REMEMBERED_THIS_SESSION`: an exact repeat within 30 minutes is a NOOP.
static REMEMBERED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
const REMEMBER_TTL: Duration = Duration::from_mins(30);

/// `rememberKey`: case and whitespace only, never punctuation.
fn remember_key(user: &str, session: &str, fact_type: &str, fact: &str) -> String {
    let norm = fact
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{user}|{session}|{fact_type}|{norm}")
}

fn recently_remembered(key: &str) -> bool {
    let now = Instant::now();
    let mut seen = REMEMBERED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.retain(|_, exp| *exp > now);
    seen.contains_key(key)
}

fn mark_remembered(key: String) {
    REMEMBERED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, Instant::now() + REMEMBER_TTL);
}

/// Logs what a background job of `user` in `workspace` used on `row`: paid by
/// the install, or by the user when the model is their own.
pub(crate) async fn log_job_usage(
    db: &PgPool,
    row: &ModelConfigRow,
    usage: &Usage,
    user: &str,
    workspace: Option<&str>,
    request_type: &str,
) {
    let logged = ModelRegistry::new(db.clone())
        .log_usage_with_cost(
            &UsageCall {
                user_id: user,
                model_name: &row.name,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                provider: Some(&row.provider),
                lookup_by_model_id: false,
            },
            UsageOptions {
                request_type: Some(request_type.into()),
                cached_input_tokens: usage.cache_read_tokens,
                cache_creation_tokens: Some(usage.cache_creation_tokens),
                reported_cost: usage.reported_cost.map(|c| json!(c)),
                usage_available: Some(usage.available),
                workspace_id: workspace.map(str::to_owned),
                funding: Some(row.job_funding()),
                ..Default::default()
            },
        )
        .await;
    if let Err(err) = logged {
        tracing::error!(%err, "Usage persistence failed");
    }
}

/// The install's models for the memory judge: the bound embedder, the LLM
/// judge on the background row it names. What they read comes from `session`:
/// its protection level decides what may leave for a remote model.
pub(crate) struct Models {
    pub(crate) state: Arc<AppState>,
    pub(crate) session: String,
    /// The workspace of `session`, for the usage of the calls.
    pub(crate) workspace: Option<String>,
}

impl JudgeModels for Models {
    fn embed(&self, text: &str) -> impl Future<Output = Result<Vec<f64>, String>> + Send {
        let (text, session) = (text.to_owned(), self.session.clone());
        async move { crate::note_embed::embed_document(&text, Content::of_session(&session)).await }
    }

    // ponytail: no decision-model shortcut (`memory.judge` site); the LLM
    // judge decides every ADD/UPDATE/DELETE/NOOP against a close match.
    async fn decide(&self, _candidate: &CandidateFact, _existing: &ScoredMemory) -> Option<String> {
        None
    }

    fn complete(
        &self,
        call: BackgroundCall,
    ) -> impl Future<Output = Result<String, String>> + Send {
        let (state, session) = (Arc::clone(&self.state), self.session.clone());
        let workspace = self.workspace.clone();
        async move {
            use octipus_agent::ChatModel;
            let db = state.db().map_err(|f| f.to_string())?.clone();
            let registry = ModelRegistry::new(db.clone());
            let name = &call.model_config_name;
            // A plugin's row is found only while a lane binds it.
            let found = if is_plugin_model_name(name) {
                registry.get_bound_plugin_model(name).await
            } else {
                registry.get_model(name).await
            };
            let row = found
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("model {name} not found"))?;
            let content = Content::of_session(&session);
            let done = crate::agent_host::KeyedProvider::new(&state, row.clone(), content)
                .complete(&call.request)
                .await
                .map_err(|e| e.message)?;
            let user = call.request.user_id.as_deref().unwrap_or_default();
            log_job_usage(
                &db,
                &row,
                &done.usage,
                user,
                workspace.as_deref(),
                call.request_type,
            )
            .await;
            Ok(done.content)
        }
    }
}

/// `String(v)` of a tool argument.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => octipus_models::js::stringify(other),
    }
}

/// `remember_this`: a fact the owner stated, in their own quoted words.
pub(crate) async fn remember_this(caller: &Caller, args: &Value) -> Value {
    let fact = js_string(args.get("fact")).trim().to_owned();
    if fact.chars().count() < 5 {
        return json!({ "stored": false, "reason": "fact too short" });
    }
    let fact_type = js_string(args.get("fact_type"));
    let confidence = args["confidence"]
        .as_f64()
        .map_or(1.0, |c| c.clamp(0.5, 1.0));
    let session = caller.session_id.as_str();
    let key =
        (!session.is_empty()).then(|| remember_key(&caller.user_id, session, &fact_type, &fact));
    if key.as_deref().is_some_and(recently_remembered) {
        return json!({ "stored": false, "action": "NOOP", "reason": "already handled this fact earlier in the session" });
    }
    if session.is_empty() {
        return json!({ "stored": false, "reason": "no conversation to quote the user from" });
    }
    let Some(state) = caller.state.upgrade() else {
        return json!({ "stored": false, "reason": "server is shutting down" });
    };
    match remember(
        &state, &caller.db, caller, &fact, &fact_type, confidence, args,
    )
    .await
    {
        Ok(Some(outcome)) => {
            if let Some(k) = key {
                mark_remembered(k);
            }
            outcome
        }
        Ok(None) => json!({ "stored": false, "reason": "judge returned no outcome" }),
        Err(reply) => reply,
    }
}

/// A personal fact may appear in a later session with a different provider.
/// Do not downgrade protected source material to a portable text fact.
pub(crate) async fn text_memory_allowed(
    db: &PgPool,
    session: &str,
    user: &str,
) -> Result<bool, sqlx::Error> {
    if crate::protection_policy::level_of(db, &Content::of_session(session)).await > 1 {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id::text=$1 AND user_id::text=$2 AND coalesce(protection_level,1)<=1)")
        .bind(session).bind(user).fetch_one(db).await
}

async fn remember(
    state: &Arc<AppState>,
    db: &PgPool,
    caller: &Caller,
    fact: &str,
    fact_type: &str,
    confidence: f64,
    args: &Value,
) -> Result<Option<Value>, Value> {
    let failed = |e: &dyn std::fmt::Display| json!({ "stored": false, "reason": e.to_string() });
    if !matches!(
        fact_type,
        "preference" | "profile" | "relationship" | "skill_observation" | "workflow_note"
    ) || fact.chars().count() > 500
        || octipus_memory::quote_basis::quote_looks_secret(fact)
    {
        return Err(json!({"stored":false,"reason":"invalid or sensitive fact"}));
    }
    if crate::learning::session_audience(db, &caller.session_id)
        .await
        .map_err(|e| failed(&e))?
        .personal_memory_off()
        || crate::learning::holds_guest_rows(db, &caller.session_id)
            .await
            .map_err(|e| failed(&e))?
    {
        return Err(
            json!({"stored":false,"reason":"personal memory requires a private owner conversation"}),
        );
    }
    let owner = load_recent_owner_messages(db, &caller.user_id, &caller.session_id, None)
        .await
        .map_err(|e| failed(&e))?;
    let ids: Vec<String> = owner.iter().map(|m| m.id.clone()).collect();
    let basis = check_quote_basis(args["quote"].as_str(), fact, &ids, &owner).map_err(|r| {
        let why = serde_json::to_value(r)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        json!({ "stored": false, "reason": format!("quote not accepted ({why}): it must be copied from one of the user's own messages in this conversation") })
    })?;
    let kind = args["kind"]
        .as_str()
        .and_then(|k| MEMORY_KINDS.into_iter().find(|m| *m == k));
    let candidate = CandidateFact {
        fact_type: fact_type.to_owned(),
        content: fact.to_owned(),
        confidence,
        kind,
        expires_at: None,
        quote: None,
        source_message_ids: Vec::new(),
    };
    let candidates = vec![Verified {
        candidate,
        basis,
        status: "stated",
    }];
    let ctx = JudgeContext {
        fail_on_error: true,
        user_id: caller.user_id.clone(),
        workspace_id: caller.workspace_id.clone(),
        model_workspace_id: caller.workspace_id.clone(),
        agent_scope: None,
    };
    let outcomes = if crate::routes::knowledge::embedding_on(db)
        .await
        .map_err(|e| failed(&e))?
    {
        judge_and_apply(
            db,
            &Models {
                state: Arc::clone(state),
                session: caller.session_id.clone(),
                workspace: caller.workspace_id.clone(),
            },
            octipus_agent::prompt::SECURITY_PREAMBLE,
            candidates,
            &ctx,
        )
        .await
    } else {
        if !text_memory_allowed(db, &caller.session_id, &caller.user_id)
            .await
            .map_err(|e| failed(&e))?
        {
            return Err(
                json!({"stored":false,"reason":"protected content stays in this conversation"}),
            );
        }
        octipus_memory::judge::store_text(db, candidates, &ctx).await
    }
    .map_err(|e| failed(&e))?;
    crate::self_changes::record_memory(db, &caller.user_id, &caller.session_id, &outcomes).await;
    Ok(outcomes.first().map(receipt))
}

fn receipt(o: &octipus_memory::judge::JudgeOutcome) -> Value {
    let action = match o.action {
        JudgeAction::Add => "ADD",
        JudgeAction::Update => "UPDATE",
        JudgeAction::Delete => "DELETE",
        JudgeAction::Noop => "NOOP",
    };
    json!({
        "stored": o.action != JudgeAction::Noop,
        "action": action,
        "memory_id": o.memory_id,
        "fact": o.candidate.candidate.content,
    })
}

/// `retrieveForContext` + `renderMemoriesBlock`: the long-term memory block
/// for a turn or a worker's brief; empty when there is none or retrieval
/// failed (never fails the turn). `query` is content of `session`: where its
/// level keeps it from the embedder, the facts are picked by access and
/// recency.
// The callers skip email, group and space/room sessions (`memoryOff`).
pub(crate) async fn memory_block(
    db: &PgPool,
    user_id: &str,
    workspace_id: Option<&str>,
    session: &str,
    agent_scope: Option<&str>,
    query: &str,
) -> String {
    use octipus_memory::repository::MemoryAccessScope;
    use octipus_memory::retrieval::{
        DEFAULT_MEMORY_TOKEN_BUDGET, MemoryContextScope, render_memories_block,
        retrieve_for_context,
    };
    let scope = MemoryContextScope {
        access: MemoryAccessScope {
            user_id: user_id.to_owned(),
            agent_scope: agent_scope.map(str::to_owned),
            workspace_id: workspace_id.map(str::to_owned),
        },
        limit: Some(20),
        query: Some(query.to_owned()),
        token_budget: None,
    };
    let embed = |q: String| async move {
        crate::note_embed::embed_document(&q, Content::of_session(session)).await
    };
    match retrieve_for_context(db, &scope, Some(embed)).await {
        Ok(rows) => render_memories_block(&rows, DEFAULT_MEMORY_TOKEN_BUDGET),
        Err(err) => {
            tracing::warn!(%err, "memory.retrieveForContext failed — proceeding without memories");
            String::new()
        }
    }
}

/// `fireMemoryUpdate`: after a root turn, learn from the owner's own words.
/// Runs only when the turn's row (the session's newest user row) is typed
/// by the owner, an embedding model is bound and the cadence is `per_turn`;
/// up to three earlier turns ride along as context, never as evidence.
// ponytail: no agent scope (a native turn carries no classifier topic); an
// email turn is not skipped (the finish hook does not know the channel).
pub(crate) async fn learn_after_turn(state: Arc<AppState>, db: PgPool, session_id: String) {
    if let Err(err) = learn(&state, &db, &session_id).await {
        tracing::warn!(%err, "memory.updateAfterTurn failed (non-fatal)");
    }
}

/// Up to three messages before the owner's (`owner`), oldest first, as
/// `(role, content)`: what the extractor reads for context, never as evidence.
/// In a chat that holds a guest's row, only what the owner typed.
pub(crate) async fn recent_context(
    db: &PgPool,
    session_id: &str,
    owner: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let typed_only = crate::learning::holds_guest_rows(db, session_id).await?;
    let mut context: Vec<(String, String)> = sqlx::query_as(
        "SELECT role::text, content FROM messages WHERE session_id::text = $1 AND id::text <> $2
            AND role IN ('user','assistant') AND coalesce(metadata->>'kind','') <> 'progress'
            AND (NOT $3 OR (role = 'user' AND coalesce(metadata->>'trigger', 'user') = 'user'
                 AND metadata->>'synthetic' IS NULL
                 AND coalesce(metadata->>'visibility', 'visible') <> 'internal'))
          ORDER BY created_at DESC LIMIT 3",
    )
    .bind(session_id)
    .bind(owner)
    .bind(typed_only)
    .fetch_all(db)
    .await?;
    context.reverse();
    Ok(context)
}

#[allow(clippy::too_many_lines)] // one port of `updateMemoriesAfterTurn`
async fn learn(state: &Arc<AppState>, db: &PgPool, session_id: &str) -> Result<(), String> {
    let cadence = match &state.native {
        Some(native) => native.settings().current().await.and_then(|s| {
            s.service
                .get("memory.extractionCadence")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        None => None,
    };
    if cadence.as_deref().is_some_and(|c| c != "per_turn") {
        return Ok(());
    }
    let e = |e: sqlx::Error| e.to_string();
    // Group threads, rooms and space sessions are never learned from.
    if crate::learning::session_audience(db, session_id)
        .await
        .map_err(e)?
        .personal_memory_off()
    {
        return Ok(());
    }
    let Some((user_id, workspace_id, newest)) =
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT s.user_id::text, s.workspace_id::text,
                (SELECT m.id::text FROM messages m WHERE m.session_id = s.id AND m.role = 'user'
                  ORDER BY m.created_at DESC LIMIT 1)
           FROM sessions s WHERE s.id::text = $1",
        )
        .bind(session_id)
        .fetch_optional(db)
        .await
        .map_err(e)?
    else {
        return Ok(());
    };
    let owner = load_recent_owner_messages(db, &user_id, session_id, Some(1))
        .await
        .map_err(|e| e.to_string())?;
    let Some(owner) = owner
        .into_iter()
        .next()
        .filter(|m| Some(&m.id) == newest.as_ref())
    else {
        return Ok(());
    };
    if octipus_memory::background::model_for(db, "embedding")
        .await
        .map_err(e)?
        .is_none()
    {
        return Ok(());
    }
    let context = recent_context(db, session_id, &owner.id).await.map_err(e)?;
    let models = Models {
        state: Arc::clone(state),
        session: session_id.to_owned(),
        workspace: workspace_id.clone(),
    };
    let input = ExtractorInput {
        owner: vec![OwnerTurn {
            id: owner.id,
            content: owner.text,
        }],
        context,
        user_id: user_id.clone(),
        workspace_id: workspace_id.clone(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        timezone: None,
    };
    let candidates = extract_facts_from_owner(
        db,
        &input,
        octipus_agent::prompt::SECURITY_PREAMBLE,
        |call| models.complete(call),
    )
    .await
    .map_err(|e| e.to_string())?;
    let (accepted, _) = verify_owner_quotes(db, &user_id, &candidates)
        .await
        .map_err(|e| e.to_string())?;
    let outcomes = judge_and_apply(
        db,
        &models,
        octipus_agent::prompt::SECURITY_PREAMBLE,
        accepted,
        &JudgeContext {
            fail_on_error: false,
            user_id: user_id.clone(),
            model_workspace_id: workspace_id.clone(),
            workspace_id,
            agent_scope: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    crate::self_changes::record_memory(db, &user_id, session_id, &outcomes).await;
    Ok(())
}

/// `workPlanRepository.read`: the session's plan, as the owner sees it.
// ponytail: owner sessions only (Node's `canActInSession` also lets a room
// requester act); rooms get a work plan when the room turn does.
async fn read_plan(db: &PgPool, caller: &Caller) -> Result<(WorkPlanState, bool), String> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT (metadata->'workPlan')::text, (context->>'planMode') FROM sessions
          WHERE id::text = $1 AND user_id::text = $2 LIMIT 1",
    )
    .bind(&caller.session_id)
    .bind(&caller.user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((stored, plan_mode)) = row else {
        return Err("Session not found".into());
    };
    let value = stored
        .map(|s| serde_json::from_str::<Value>(&s).map(octipus_models::js::normalize))
        .transpose()
        .map_err(|e| e.to_string())?;
    Ok((
        WorkPlanState::from_stored(value.as_ref())?,
        plan_mode.as_deref() == Some("true"),
    ))
}

/// `get_work_plan`.
pub(crate) async fn get_work_plan(caller: &Caller) -> Result<String, String> {
    let (plan, _) = read_plan(&caller.db, caller).await?;
    serde_json::to_string(&plan).map_err(|e| e.to_string())
}

/// `saveWorkPlan`: compare-and-set on the revision the plan was made from.
async fn save_plan(caller: &Caller, revision: u64, next: &WorkPlanState) -> Result<(), String> {
    let value = serde_json::to_value(next).map_err(|e| e.to_string())?;
    let saved = sqlx::query(
        "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{workPlan}', $3::jsonb),
           updated_at = now()
         WHERE id::text = $1 AND user_id::text = $2
           AND COALESCE((metadata->'workPlan'->>'revision')::bigint, 0) = $4",
    )
    .bind(&caller.session_id)
    .bind(&caller.user_id)
    .bind(value.to_string())
    .bind(i64::try_from(revision).unwrap_or(i64::MAX))
    .execute(&caller.db)
    .await
    .map_err(|e| e.to_string())?;
    if saved.rows_affected() == 0 {
        return Err("Plan changed: reload the work plan and resend.".into());
    }
    if let Some(state) = caller.state.upgrade() {
        crate::routes::sessions::publish(
            &state,
            "session.plan_updated",
            "work-plan",
            &caller.user_id,
            &caller.session_id,
            json!({ "revision": next.revision }),
        );
    }
    Ok(())
}

/// `exit_plan_mode`: the finished proposal saved on the visible work plan
/// (`submitWorkPlan`). Plan mode stays on.
// `final`: the loop turns tools off once it ran (`Agent::with_final_tools`).
pub(crate) async fn exit_plan_mode(caller: &Caller, args: &Value) -> Result<String, String> {
    let details = args
        .get("plan")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if details.is_empty() {
        return Err(
            "exit_plan_mode requires the plan itself — call it with the full markdown.".into(),
        );
    }
    let (state, plan_mode) = read_plan(&caller.db, caller).await?;
    if !plan_mode {
        return Err("Plan mode is not on for this session.".into());
    }
    let current = state
        .current
        .as_ref()
        .filter(|c| c.kind == PlanKind::Proposal)
        .ok_or("Publish the proposed implementation steps with update_work_plan before submitting the detailed plan.")?;
    if current
        .steps
        .iter()
        .any(|s| s.status != StepStatus::Pending)
    {
        return Err("A proposed implementation plan must contain only pending steps.".into());
    }
    if current
        .feedback
        .iter()
        .any(|f| f.status == octipus_agent::work_plan::FeedbackStatus::Pending)
    {
        return Err("Address pending plan feedback before submitting the revised plan.".into());
    }
    let input = octipus_agent::work_plan::PlanUpdate::parse(&json!({
        "revision": state.revision, "kind": "proposal", "title": current.title,
        "goal": current.goal, "details": details, "steps": current.steps,
        "summary": "Submitted the detailed implementation plan for review.",
        "feedbackResponses": [],
    }))?;
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let next = revise_work_plan(&state, input, &now, || uuid::Uuid::new_v4().to_string())?;
    save_plan(caller, state.revision, &next).await?;
    let plan_id = next.current.as_ref().map(|p| p.id.clone());
    Ok(json!({
        "submitted": true, "planId": plan_id, "revision": next.revision, "plan": details,
        "note": "Plan saved and submitted for review. Present it to the user and STOP. Plan mode remains on. The user may request revisions or explicitly turn plan mode off later; `/plan off` only changes tool availability and does not approve this plan or start implementation.",
    })
    .to_string())
}

/// `update_work_plan`: a patch or a full revision, saved compare-and-set on
/// the revision it was made from.
pub(crate) async fn update_work_plan(caller: &Caller, args: &Value) -> Result<String, String> {
    let db = &caller.db;
    let (current, plan_mode) = read_plan(db, caller).await?;
    let mut input = parse_work_plan_input(&current, args)?;
    if plan_mode {
        input.kind = PlanKind::Proposal;
    }
    if input.kind == PlanKind::Proposal
        && input.steps.iter().any(|s| s.status != StepStatus::Pending)
    {
        return Err("A proposal must publish the future implementation steps with pending status. Do not mark planning, research, design, or writing the proposal as completed work.".into());
    }
    if input.kind == PlanKind::Proposal && !plan_mode && input.details.is_none() {
        return Err(
            "A plan-only proposal must include the complete markdown artifact in details.".into(),
        );
    }
    let (revision, new_plan) = (input.revision, input.new_plan);
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let next = revise_work_plan(&current, input, &now, || uuid::Uuid::new_v4().to_string())?;
    save_plan(caller, revision, &next).await?;
    let plan = next.current.as_ref().ok_or("no plan after the revision")?;
    let before = current.current.as_ref();
    let changed: Vec<Value> = plan
        .steps
        .iter()
        .filter(|step| {
            new_plan || before.and_then(|b| b.steps.iter().find(|s| s.id == step.id)) != Some(step)
        })
        .map(|s| json!({ "id": s.id, "title": s.title, "status": s.status }))
        .collect();
    Ok(json!({
        "revision": next.revision,
        "planId": plan.id,
        "kind": plan.kind,
        "changedSteps": changed,
        "pendingFeedbackCount": plan.feedback.iter().filter(|f| f.status == octipus_agent::work_plan::FeedbackStatus::Pending).count(),
    })
    .to_string())
}
