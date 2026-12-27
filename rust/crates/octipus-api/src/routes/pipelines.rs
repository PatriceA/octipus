//! `/api/pipelines/*`, dark (3j-3b-6b): src/api/routes/pipelines.ts over the
//! pipeline tables, with the pipeline manager effects these routes trigger
//! (`pause`, `stop`, the plan's work-plan mirror and the run log).
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `pipelines`; listed in `native-routes.json` since the joint cutover (c9764a53).
//!
//! Bodies are read as Node's `parseBody` reads them ([`NodeBody`]).
//!
//! A create or resume that passes every refusal starts the walk on the
//! agent host's pipeline manager (`crate::agent_host::pipeline_effects`) and
//! answers at once; the run goes on in the background.

use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode};
use axum::routing::{MethodRouter, get, patch, post};
use octipus_agent::pipeline_lanes::{check_dependencies, normalize_touches};
use octipus_agent::pipeline_stops::pipeline_budget;
use octipus_agent::pipeline_walk::{
    NodeRow, PlanItem, RunConfig, StopActor, request_pause, stop_pipeline,
};
use octipus_agent::work_plan::sync_work_plan;
use octipus_artifacts::repository::assert_no_credential_templates;
use octipus_models::js;
use octipus_rag::workspace_rule;
use octipus_tools::plan::normalize_acceptance;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::notifications::query_map;
use super::spaces::{Out, Refusal, Sp, done, iso, object};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::project_folder::Error as ProjectError;

/// `TOKEN_BUDGET_DEFAULTS.pipeline`.
const DEFAULT_TOKEN_BUDGET: f64 = 10_000_000.0;

pub(crate) fn api_routes() -> Vec<(&'static str, MethodRouter<Arc<AppState>>)> {
    vec![
        ("/api/pipelines", get(list).post(create)),
        ("/api/pipelines/types", get(types)),
        (
            "/api/pipelines/templates",
            get(templates).post(create_template),
        ),
        ("/api/pipelines/templates/import", post(import_template)),
        (
            "/api/pipelines/templates/{id}",
            axum::routing::put(update_template).delete(delete_template),
        ),
        ("/api/pipelines/templates/{id}/export", get(export_template)),
        ("/api/pipelines/{id}", get(get_one)),
        ("/api/pipelines/{id}/approve/{stageId}", post(approve)),
        ("/api/pipelines/{id}/plan", get(plan).post(add_items)),
        (
            "/api/pipelines/{id}/plan/{itemId}",
            patch(update_item).delete(delete_item),
        ),
        ("/api/pipelines/{id}/settings", patch(settings)),
        ("/api/pipelines/{id}/checkpoints", get(checkpoints)),
        (
            "/api/pipelines/{id}/checkpoints/{seq}",
            patch(edit_checkpoint),
        ),
        ("/api/pipelines/{id}/pause", post(pause)),
        ("/api/pipelines/{id}/resume", post(resume)),
        (
            "/api/pipelines/{id}/permission-profile",
            axum::routing::put(permission_profile),
        ),
        ("/api/pipelines/{id}/stop", post(stop)),
    ]
}

// ── rows ─────────────────────────────────────────────────────────────────

pub(crate) fn pipeline_json() -> String {
    format!(
        "json_build_object('id', p.id, 'rootAgentId', p.root_agent_id, 'sessionId', p.session_id,
        'userId', p.user_id, 'workspaceId', p.workspace_id, 'title', p.title, 'type', p.type,
        'description', p.description, 'status', p.status, 'currentNodeKey', p.current_node_key,
        'summary', p.summary, 'metadata', p.metadata, 'maxParallelItems', p.max_parallel_items,
        'createdAt', {}, 'updatedAt', {}, 'completedAt', {})::text",
        iso("p.created_at"),
        iso("p.updated_at"),
        iso("p.completed_at")
    )
}

fn item_json() -> String {
    format!(
        "json_build_object('id', id, 'pipelineId', pipeline_id, 'ordinal', ordinal, 'title', title,
        'detail', detail, 'acceptance', acceptance, 'status', status,
        'createdByNodeKey', created_by_node_key, 'createdByUserId', created_by_user_id,
        'dependsOn', depends_on, 'touches', touches, 'parallel', parallel, 'lane', lane,
        'result', result, 'error', error, 'createdAt', {}, 'updatedAt', {}, 'completedAt', {})::text",
        iso("created_at"),
        iso("updated_at"),
        iso("completed_at")
    )
}

fn node_json() -> String {
    format!(
        "json_build_object('id', id, 'pipelineId', pipeline_id, 'nodeKey', node_key, 'kind', kind,
        'name', name, 'role', role, 'model', model, 'toolIds', skill_ids,
        'systemPrompt', system_prompt, 'input', input, 'output', output,
        'workerAgentId', worker_agent_id, 'status', status, 'requiresApproval', requires_approval,
        'approvedAt', {}, 'approvedBy', approved_by, 'ordinal', ordinal,
        'parentNodeKey', parent_node_key, 'visits', visits, 'tokensUsed', tokens_used,
        'maxTokens', max_tokens, 'error', error, 'createdAt', {}, 'completedAt', {})::text",
        iso("approved_at"),
        iso("created_at"),
        iso("completed_at")
    )
}

const EDGE_JSON: &str = "json_build_object('id', id, 'pipelineId', pipeline_id,
    'fromNodeKey', from_node_key, 'toNodeKey', TO_NODE_KEY, -- upper case: keeps the D14 hand-over grep exact
    'condition', condition,
    'maxTraversals', max_traversals, 'traversals', traversals, 'ordinal', ordinal)::text";

fn checkpoint_json() -> String {
    format!(
        "json_build_object('seq', seq, 'pipelineId', pipeline_id, 'nodeKey', node_key,
        'state', state, 'createdAt', {})::text",
        iso("created_at")
    )
}

fn template_json() -> String {
    format!(
        "json_build_object('id', id, 'userId', user_id, 'name', name, 'description', description,
        'isPreset', is_preset, 'steps', steps, 'parameters', parameters,
        'shippedHash', shipped_hash, 'createdAt', {}, 'updatedAt', {})::text",
        iso("created_at"),
        iso("updated_at")
    )
}

fn parse(row: &str) -> Out<Value> {
    serde_json::from_str(row).map_err(fail)
}

fn parse_all(rows: &[String]) -> Out<Vec<Value>> {
    rows.iter().map(|r| parse(r)).collect()
}

fn fail(e: impl std::fmt::Display) -> Refusal {
    Refusal::Fail(Failure::internal(e.to_string()))
}

fn invalid() -> Refusal {
    Refusal::Fail(Failure::Validation("body".into()))
}

/// `return { error }`: 200, status not set.
#[allow(clippy::unnecessary_wraps)] // the handlers' answer, as `return error(..)`
fn error(message: impl Into<String>) -> Out<Reply> {
    Ok(Reply::ok(json!({ "error": message.into() })))
}

/// `set.status = status; return { error }`.
#[allow(clippy::unnecessary_wraps)] // the handlers' answer, as `return refused(..)`
fn refused(status: StatusCode, message: impl Into<String>) -> Out<Reply> {
    Ok(Reply::status(status, json!({ "error": message.into() })))
}

fn db(state: &AppState) -> Out<&PgPool> {
    state
        .native
        .as_ref()
        .map(|n| &n.db)
        .ok_or_else(|| fail("native route without a database"))
}

// ── the caller ───────────────────────────────────────────────────────────

/// The authenticated caller: id, admin flag, and the space the request acts
/// in (`contentRepos`: a space scope, else the personal one).
struct Who {
    id: String,
    admin: bool,
    space: Option<String>,
}

/// `!user || !isAuthenticated(principal)`. The auth guard answers anonymous
/// requests first, so this is the guard's twin, not a reachable path.
fn who(p: &Principal) -> Out<Who> {
    let user = p.user.as_ref().ok_or_else(|| {
        Refusal::Reply(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ))
    })?;
    Ok(Who {
        id: user.id.clone(),
        admin: user.is_admin,
        space: match &p.workspace {
            Some(Workspace::Shared { id, .. }) => Some(id.clone()),
            _ => None,
        },
    })
}

/// `contentRepos(principal).pipelines.findById`: in a space the caller's own
/// runs there; personally the caller's (any for an admin), never a space's.
async fn find(db: &PgPool, w: &Who, id: &str) -> Out<Option<Value>> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM pipelines p WHERE p.id = $1::uuid AND CASE WHEN $2::uuid IS NOT NULL
            THEN p.workspace_id = $2::uuid AND p.user_id = $3::uuid
            ELSE (p.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw
                    WHERE pw.id = p.workspace_id AND pw.kind = 'personal'))
                 AND ($4 OR p.user_id = $3::uuid) END
          LIMIT 1",
        pipeline_json()
    )))
    .bind(id)
    .bind(w.space.as_deref())
    .bind(&w.id)
    .bind(w.admin)
    .fetch_optional(db)
    .await?;
    row.as_deref().map(parse).transpose()
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

async fn plan_items(db: impl sqlx::PgExecutor<'_>, pipeline: &str) -> Out<Vec<Value>> {
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at",
        item_json()
    )))
    .bind(pipeline)
    .fetch_all(db)
    .await?;
    parse_all(&rows)
}

async fn sync(conn: &mut PgConnection, pipeline: &str) -> Out<()> {
    sync_work_plan(conn, pipeline).await.map_err(fail)
}

/// `recordRunEvent`: appended, a failure logged and never thrown.
async fn record_lane_event(db: &PgPool, run: &str, subject: &str, id: &str, payload: &Value) {
    let inserted = sqlx::query(
        "INSERT INTO run_events (run_id, subject, subject_id, parent_subject_id, event, payload)
         VALUES ($1::uuid, $2::run_event_subject, $3, NULL, 'lane', $4::jsonb)",
    )
    .bind(run)
    .bind(subject)
    .bind(id)
    .bind(payload.to_string())
    .execute(db)
    .await;
    if let Err(err) = inserted {
        tracing::error!(%err, "run-log append failed — continuing (the log is an aid, not the critical path)");
    }
}

/// Whether the front buffers the body: every route with a body schema
/// (not `pause`, `stop` or `approve`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    match *method {
        Method::PUT | Method::PATCH => true,
        Method::POST => {
            !(rest.ends_with("/pause") || rest.ends_with("/stop") || rest.contains("/approve/"))
        }
        _ => false,
    }
}

/// A body as Node's `parseBody` leaves it, re-encoded as JSON for the
/// schema checks: empty stays empty (`undefined`), form-encoded becomes an
/// object of strings, JSON is kept when the type names json or the text
/// starts `{`/`[` and parses, anything else is the text as a JSON string.
// ponytail: a multipart body is read as text where Node builds an object of
// its parts; port the form-data branch when a client sends one here.
pub(crate) struct NodeBody(pub(crate) Bytes);

impl<S: Send + Sync> axum::extract::FromRequest<S> for NodeBody {
    type Rejection = axum::response::Response;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::response::IntoResponse;
        let ty = req
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self(as_node_parsed(&ty, bytes)))
    }
}

fn as_node_parsed(ty: &str, bytes: Bytes) -> Bytes {
    if bytes.is_empty() {
        return bytes;
    }
    let text = String::from_utf8_lossy(&bytes);
    let value = if ty.contains("application/x-www-form-urlencoded") {
        Value::Object(
            url::form_urlencoded::parse(text.as_bytes())
                .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
                .collect(),
        )
    } else if (ty.contains("json") || text.starts_with('{') || text.starts_with('['))
        && serde_json::from_slice::<Value>(&bytes).is_ok()
    {
        return bytes;
    } else {
        Value::String(text.into_owned())
    };
    Bytes::from(value.to_string())
}

/// `API_APPROVAL_TIMEOUT_MS`.
const API_APPROVAL_TIMEOUT_MS: f64 = 15.0 * 60_000.0;

/// The process's pipeline manager (`getPipelineManager`).
fn walker(state: &AppState) -> Out<Arc<crate::agent_host::pipeline_effects::Pipelines>> {
    state
        .agents
        .get()
        .map(|h| Arc::clone(&h.pipelines))
        .ok_or_else(|| fail("agent runtime not ready"))
}

/// Recipe params as template variables (`param.<key>`): a string as it is,
/// anything else as JSON.
fn template_params(params: &Map<String, Value>) -> Vec<(String, String)> {
    params
        .iter()
        .map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            (k.clone(), text)
        })
        .collect()
}

/// A template's stored steps, by id or by name within what `user` may run
/// (`getPipelineTemplate`).
async fn template_steps(db: &PgPool, user: &str, name_or_id: &str) -> Out<Option<Value>> {
    let steps: Option<String> = sqlx::query_scalar(
        "SELECT steps::text FROM pipeline_templates
          WHERE (name = $1 OR id::text = $1)
            AND (user_id = $2::uuid OR is_preset OR user_id IS NULL)
          ORDER BY (name = $1) DESC LIMIT 1",
    )
    .bind(name_or_id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    steps
        .map(|s| serde_json::from_str(&s).map_err(fail))
        .transpose()
}

// ── bodies (Elysia `t.Object`, additionalProperties false) ───────────────

fn opt_string(b: &Map<String, Value>, key: &str) -> Out<Option<String>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(invalid()),
    }
}

fn opt_number(b: &Map<String, Value>, key: &str) -> Out<Option<f64>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => n.as_f64().map(Some).ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

fn opt_bool(b: &Map<String, Value>, key: &str) -> Out<Option<bool>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid()),
    }
}

fn opt_strings(b: &Map<String, Value>, key: &str) -> Out<Option<Vec<String>>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect::<Out<Vec<_>>>()
            .map(Some),
        _ => Err(invalid()),
    }
}

fn only(b: &Map<String, Value>, allowed: &[&str]) -> Out<()> {
    if b.keys().all(|k| allowed.contains(&k.as_str())) {
        Ok(())
    } else {
        Err(invalid())
    }
}

pub(crate) struct CreateBody {
    pub(crate) template: String,
    pub(crate) description: String,
    pub(crate) title: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) max_retries: Option<f64>,
    pub(crate) approval_timeout: Option<f64>,
    pub(crate) params: Map<String, Value>,
    /// `permissionProfile`: approved once by the owner before any stage.
    pub(crate) permission_profile: Option<Value>,
    pub(crate) max_parallel_items: Option<f64>,
    /// `context.attended`: a chat turn can answer prompts; the API cannot.
    pub(crate) attended: bool,
}

/// `POST /api/pipelines`'s schema.
fn create_body(b: &Map<String, Value>) -> Out<CreateBody> {
    only(
        b,
        &[
            "templateName",
            "description",
            "title",
            "sessionId",
            "maxRetries",
            "permissionProfile",
            "approvalTimeoutMs",
            "params",
            "maxParallelItems",
        ],
    )?;
    let template = opt_string(b, "templateName")?.filter(|s| js::utf16_len(s) >= 1);
    let description = opt_string(b, "description")?.filter(|s| js::utf16_len(s) >= 1);
    let title = opt_string(b, "title")?;
    let max_retries = opt_number(b, "maxRetries")?;
    let approval_timeout = opt_number(b, "approvalTimeoutMs")?;
    if approval_timeout.is_some_and(|n| n < 0.0) {
        return Err(invalid());
    }
    if b.get("params").is_some_and(|p| !p.is_object()) {
        return Err(invalid());
    }
    let (Some(template), Some(description)) = (template, description) else {
        return Err(invalid());
    };
    Ok(CreateBody {
        template,
        description,
        title,
        session: opt_string(b, "sessionId")?,
        max_retries,
        approval_timeout,
        permission_profile: b.get("permissionProfile").filter(|v| !v.is_null()).cloned(),
        max_parallel_items: opt_number(b, "maxParallelItems")?,
        attended: false,
        params: b
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    })
}

/// `t.Optional(t.Object({ fromSeq: t.Optional(t.Number()) }))`.
/// `POST /resume`: Node's `{ fromSeq? }`, plus the coordinator targets the
/// root pipeline tools need (known issues #35, #49): `itemId` and
/// `fromStage` rewind one item, `resumeLanes` picks blocked lanes up again.
/// `fromSeq` does not combine with them.
#[derive(Default)]
struct ResumeBody {
    from_seq: Option<f64>,
    item: Option<String>,
    from_stage: Option<String>,
    lanes: Option<Vec<String>>,
    /// Not in the HTTP body: a monitor wake's resume, which nobody attends.
    unattended: bool,
}

fn resume_body(v: &Value) -> Out<ResumeBody> {
    let b = v.as_object().ok_or_else(invalid)?;
    only(b, &["fromSeq", "itemId", "fromStage", "resumeLanes"])?;
    let body = ResumeBody {
        from_seq: opt_number(b, "fromSeq")?,
        item: opt_string(b, "itemId")?,
        from_stage: opt_string(b, "fromStage")?,
        lanes: opt_strings(b, "resumeLanes")?,
        unattended: false,
    };
    let targeted = body.item.is_some() || body.from_stage.is_some() || body.lanes.is_some();
    if body.from_seq.is_some() && targeted {
        return Err(invalid());
    }
    Ok(body)
}

/// `{ profile: t.Unknown(), confirmed: t.Literal(true) }`.
fn profile_body(b: &Map<String, Value>) -> Out<(&Value, bool)> {
    only(b, &["profile", "confirmed"])?;
    let profile = b.get("profile").ok_or_else(invalid)?;
    if b.get("confirmed") != Some(&Value::Bool(true)) {
        return Err(invalid());
    }
    Ok((profile, true))
}

/// `proposedPipelinePermissionProfileSchema.safeParse(profile).success`
/// (src/shared/pipeline-permissions.ts, strict).
pub(crate) fn profile_valid(v: &Value) -> bool {
    static HOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[a-z0-9.-]+$").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    static PROJECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[a-z0-9_-]+$").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    const KEYS: [&str; 13] = [
        "executionScope",
        "repoPath",
        "repoPaths",
        "allowTimedOutCommands",
        "commands",
        "publicHosts",
        "packageManagers",
        "dockerProjects",
        "hostServices",
        "rememberDecisions",
        "overnight",
        "autoApproveGates",
        "allowCheckpointReplay",
    ];
    let Some(o) = v.as_object() else {
        return false;
    };
    let nonempty = |s: &str| js::utf16_len(s) >= 1;
    let list = |key: &str, max: usize, each: &dyn Fn(&str) -> bool| match o.get(key) {
        None => true,
        Some(Value::Array(a)) => a.len() <= max && a.iter().all(|x| x.as_str().is_some_and(each)),
        _ => false,
    };
    let flag = |key: &str| o.get(key).is_none_or(Value::is_boolean);
    o.keys().all(|k| KEYS.contains(&k.as_str()))
        && o.get("executionScope")
            .is_none_or(|s| matches!(s.as_str(), Some("commands" | "run")))
        && o.get("repoPath")
            .and_then(Value::as_str)
            .is_some_and(nonempty)
        && list("repoPaths", 30, &nonempty)
        && list("commands", 100, &nonempty)
        && list("publicHosts", 30, &|s| HOST.is_match(s))
        && list("packageManagers", usize::MAX, &|s| {
            matches!(s, "npm" | "pnpm" | "yarn" | "go")
        })
        && list("dockerProjects", usize::MAX, &|s| PROJECT.is_match(s))
        && [
            "allowTimedOutCommands",
            "hostServices",
            "rememberDecisions",
            "overnight",
            "autoApproveGates",
            "allowCheckpointReplay",
        ]
        .iter()
        .all(|k| flag(k))
}

// ── runs ─────────────────────────────────────────────────────────────────

/// `GET /api/pipelines`: the runs of the request's workspace and those
/// without one; an admin sees every user's, a user theirs; never a space's
/// (`withoutSpaceRows`). With `rootAgentId`, the run that agent leads,
/// whatever personal workspace it is in: an agent's page opens from any.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let q = query_map(raw.as_deref());
            let root = q.get("rootAgentId");
            let ws = p.workspace_id().filter(|_| root.is_none());
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM pipelines p WHERE ($1 OR p.user_id = $2::uuid) AND {}
                   AND ($4::text IS NULL OR p.root_agent_id = $4)
                 ORDER BY p.created_at DESC",
                pipeline_json(),
                workspace_rule("p.workspace_id", "$3")
            )))
            .bind(w.admin)
            .bind(&w.id)
            .bind(ws)
            .bind(root)
            .fetch_all(db(&state)?)
            .await?;
            Ok(Reply::ok(json!({ "pipelines": parse_all(&rows)? })))
        }
        .await,
    )
}

/// `POST /api/pipelines`: the refusals, then the run, answered 202 as soon
/// as it has an id.
#[allow(clippy::too_many_lines)] // one port of the route
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let Ok(Value::Object(b)) = serde_json::from_slice(&bytes).map(js::normalize) else {
                return Err(invalid());
            };
            let body = create_body(&b)?;
            create_run(&state, &p, body).await
        }
        .await,
    )
}

/// The refusals, then the run, answered 202 as soon as it has an id.
#[allow(clippy::too_many_lines)] // one port of the route
pub(crate) async fn create_run(
    state: &Arc<AppState>,
    p: &Principal,
    body: CreateBody,
) -> Out<Reply> {
    {
        {
            let w = who(p)?;
            let db = db(state)?;
            let templates = available_templates(db, Some(&w.id)).await?;
            let wanted = body.template.to_lowercase();
            let matched = templates.iter().find(|t| {
                str_of(t, "name").to_lowercase() == wanted || str_of(t, "id") == body.template
            });
            let Some(matched) = matched else {
                let names: Vec<&Value> = templates.iter().map(|t| &t["name"]).collect();
                return Ok(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": format!("Unknown pipeline template \"{}\"", body.template),
                        "available": names,
                    }),
                ));
            };
            let (template_id, template_name) = (
                str_of(matched, "id").to_owned(),
                str_of(matched, "name").to_owned(),
            );
            // ponytail: a space run needs `resolveAgentScope` (member role,
            // space trigger and funding); refused loudly until it is ported.
            if w.space.is_some() {
                return Err(fail(
                    "Pipelines in a shared space are not supported natively yet",
                ));
            }
            if let Some(session) = &body.session {
                // `repos.sessions.findById`: the caller's own session, of the
                // request's workspace.
                let found: bool = is_uuid(session)
                    && sqlx::query_scalar(AssertSqlSafe(format!(
                        "SELECT EXISTS (SELECT 1 FROM sessions s WHERE s.id = $1::uuid AND s.user_id = $2::uuid AND {})",
                        workspace_rule("s.workspace_id", "$3")
                    )))
                    .bind(session)
                    .bind(&w.id)
                    .bind(p.workspace_id())
                    .fetch_one(db)
                    .await?;
                if !found {
                    return refused(StatusCode::NOT_FOUND, "Session not found");
                }
            }
            let registry = octipus_models::registry::ModelRegistry::new(db.clone());
            if registry.get_default_model().await?.is_none() {
                return refused(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "No default model configured — bind one on the Models page first",
                );
            }
            let manager = walker(state)?;
            let title_source = body
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(&body.description);
            let title = title_source[..js::utf16_to_byte(title_source, 100)].to_owned();
            let session = if let Some(s) = body.session.clone() {
                s
            } else {
                {
                    let channel: String = uuid::Uuid::new_v4()
                        .simple()
                        .to_string()
                        .chars()
                        .take(8)
                        .collect();
                    let workspace = match &p.workspace {
                        Some(Workspace::Personal { id }) => Some(id.clone()),
                        _ => None,
                    };
                    sqlx::query_scalar(
                        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title)
                         VALUES ($1::uuid, $2::uuid, 'api', $3, $4) RETURNING id::text",
                    )
                    .bind(&w.id)
                    .bind(workspace)
                    .bind(format!("pipeline-{channel}"))
                    .bind(&title)
                    .fetch_one(db)
                    .await?
                }
            };
            let workspace_id: Option<String> =
                sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id = $1::uuid")
                    .bind(&session)
                    .fetch_one(db)
                    .await?;
            let Some(steps) = template_steps(db, &w.id, &template_id).await? else {
                return refused(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown pipeline template \"{template_name}\""),
                );
            };
            let specs = crate::agent_host::pipeline_effects::template_specs(db, &steps)
                .await
                .map_err(fail)?;
            let max_retries = match body.max_retries {
                None => None,
                Some(m) if m.fract() == 0.0 && (0.0..=10.0).contains(&m) => {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // checked above
                    Some(m as u32)
                }
                Some(_) => {
                    return refused(
                        StatusCode::BAD_REQUEST,
                        "maxRetries must be an integer between 0 and 10",
                    );
                }
            };
            let max_parallel = match body.max_parallel_items {
                None => None,
                Some(m) if m.fract() == 0.0 && (1.0..=32.0).contains(&m) => {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // checked above
                    Some(m as u8)
                }
                Some(_) => {
                    return refused(
                        StatusCode::BAD_REQUEST,
                        "maxParallelItems must be an integer from 1 to 32",
                    );
                }
            };
            let profile = match &body.permission_profile {
                None => None,
                Some(raw) => {
                    if !profile_valid(raw) {
                        return refused(StatusCode::BAD_REQUEST, "Invalid run permission profile");
                    }
                    let profile = complete_profile(raw);
                    assert_no_credential_templates([], Some(&profile)).map_err(fail)?;
                    // Stage shells accept the server-configured additional repositories too.
                    let sp = Sp::new(state).await?;
                    let extra =
                        super::tools::workspace_config(&sp.settings().service).additional_paths;
                    let in_scope = match super::sessions::find_any(db, &session).await? {
                        Some(s) => {
                            match super::sessions::files::session_fs(state, p, &s, &extra).await {
                                Ok(fs) => std::iter::once(&profile["repoPath"])
                                    .chain(profile["repoPaths"].as_array().into_iter().flatten())
                                    .filter_map(Value::as_str)
                                    .all(|repo| fs.resolve(repo).is_ok()),
                                Err(_) => false,
                            }
                        }
                        None => false,
                    };
                    if !in_scope {
                        return refused(
                            StatusCode::BAD_REQUEST,
                            "A repository is outside the accessible workspace directories",
                        );
                    }
                    Some(profile)
                }
            };
            let options = octipus_agent::pipeline_walk::CreateOptions {
                max_parallel_items: max_parallel,
                permission_profile: profile,
            };
            let sp = Sp::new(state).await?;
            #[allow(clippy::cast_possible_truncation)] // a configured token count
            let budget = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
            let root: String = uuid::Uuid::new_v4()
                .simple()
                .to_string()
                .chars()
                .take(12)
                .collect();
            let cfg = RunConfig {
                root_agent_id: format!("pipeline-api-{root}"),
                session_id: session.clone(),
                user_id: w.id.clone(),
                workspace_id,
                title,
                type_: template_name.clone(),
                description: body.description.clone(),
                params: template_params(&body.params),
                max_retries,
                // `channelCanPrompt('api')`; a chat turn that started it can answer.
                attended: Some(body.attended),
                default_token_budget: budget,
                remote: false,
                space: false,
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // non-negative ms
            let timeout = std::time::Duration::from_millis(
                body.approval_timeout.unwrap_or(API_APPROVAL_TIMEOUT_MS) as u64,
            );
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
            let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
            let send = {
                let tx = Arc::clone(&tx);
                move |r: Result<String, String>| {
                    if let Some(tx) = tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ = tx.send(r);
                    }
                }
            };
            let send_id = send.clone();
            let walk = Arc::clone(&manager);
            let (log_session, log_template) = (session.clone(), template_name.clone());
            tokio::spawn(async move {
                let created = |id: &str| {
                    walk.effects().set_approval_timeout(id, timeout);
                    send_id(Ok(id.to_owned()));
                };
                match Box::pin(walk.create_and_run_with(&cfg, &specs, &options, created)).await {
                    Ok(_) => tracing::info!(
                        session_id = log_session,
                        template = log_template,
                        "API-started pipeline finished"
                    ),
                    Err(err) => {
                        tracing::error!(%err, session_id = log_session, template = log_template, "API-started pipeline failed");
                        send(Err(err.to_string()));
                    }
                }
                send(Err("pipeline finished without ever reporting an id".into()));
            });
            match rx.await {
                Ok(Ok(id)) => Ok(Reply::status(
                    StatusCode::ACCEPTED,
                    json!({ "pipelineId": id, "sessionId": session, "template": template_name, "status": "running" }),
                )),
                Ok(Err(message)) => refused(StatusCode::BAD_REQUEST, message),
                Err(_) => refused(
                    StatusCode::BAD_REQUEST,
                    "pipeline finished without ever reporting an id",
                ),
            }
        }
    }
}

/// What `createAndRunPipeline` needs before it can start: a default model and
/// the template's stages. A background caller checks it before it claims work.
///
/// # Errors
/// The default model or the template is missing.
pub(crate) async fn unattended_specs(
    state: &Arc<AppState>,
    user: &str,
    (template_id, template_name): (&str, &str),
) -> Result<Vec<octipus_agent::pipeline_walk::StageSpec>, String> {
    let db = state.db().map_err(|f| f.to_string())?;
    if octipus_models::registry::ModelRegistry::new(db.clone())
        .get_default_model()
        .await
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err("No default model configured — bind one on the Models page first".into());
    }
    let steps = template_steps(db, user, template_id)
        .await
        .map_err(|_| "pipeline template unreadable".to_owned())?
        .ok_or_else(|| format!("Unknown pipeline template \"{template_name}\""))?;
    crate::agent_host::pipeline_effects::template_specs(db, &steps).await
}

/// `createAndRunPipeline` for a background caller (a role heartbeat): the
/// run is unattended and awaited to its end. `on_created` gets the id before
/// any stage runs.
///
/// # Errors
/// The run could not start.
pub(crate) async fn run_unattended(
    state: &Arc<AppState>,
    (user, session): (&str, &str),
    (template_name, specs): (&str, &[octipus_agent::pipeline_walk::StageSpec]),
    (title, description): (&str, &str),
    on_created: impl FnOnce(&str),
) -> Result<String, String> {
    let db = state.db().map_err(|f| f.to_string())?;
    let workspace_id: Option<String> =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id = $1::uuid")
            .bind(session)
            .fetch_one(db)
            .await
            .map_err(|e| e.to_string())?;
    let sp = Sp::new(state)
        .await
        .map_err(|_| "settings unavailable".to_owned())?;
    #[allow(clippy::cast_possible_truncation)] // a configured token count
    let budget = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
    let root: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(12)
        .collect();
    let cfg = RunConfig {
        root_agent_id: format!("pipeline-api-{root}"),
        session_id: session.to_owned(),
        user_id: user.to_owned(),
        workspace_id,
        title: title[..js::utf16_to_byte(title, 100)].to_owned(),
        type_: template_name.to_owned(),
        description: description.to_owned(),
        params: Vec::new(),
        max_retries: None,
        // Nobody is watching: a step's sign-off waits for the owner.
        attended: Some(false),
        default_token_budget: budget,
        remote: false,
        space: false,
    };
    let walk = walker(state).map_err(|_| "agent runtime not ready".to_owned())?;
    let (id, _) = Box::pin(walk.create_and_run(&cfg, specs, on_created))
        .await
        .map_err(|e| e.to_string())?;
    Ok(id)
}

/// `resumeReviewed`'s context for a stored run: its owner, session and
/// recorded options, attended as its session's channel can prompt.
async fn resume_config(db: &PgPool, pipeline: &Value, budget: i64) -> Out<RunConfig> {
    let id = str_of(pipeline, "id");
    let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT p.root_agent_id, s.channel_type, w.kind, p.workspace_id::text
           FROM pipelines p LEFT JOIN sessions s ON s.id = p.session_id
           LEFT JOIN workspaces w ON w.id = p.workspace_id WHERE p.id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    let metadata = &pipeline["metadata"];
    let overnight = metadata["permissionProfile"]["profile"]["overnight"] == json!(true);
    let promptable = row.1.as_deref().is_some_and(|c| {
        !matches!(
            c,
            "api"
                | "hook"
                | "heartbeat"
                | "monitor"
                | "cron"
                | "agent"
                | "qa-demo"
                | "remote-room"
                | "email"
        )
    });
    Ok(RunConfig {
        root_agent_id: row.0,
        session_id: str_of(pipeline, "sessionId").to_owned(),
        user_id: str_of(pipeline, "userId").to_owned(),
        workspace_id: row.3,
        title: str_of(pipeline, "title").to_owned(),
        type_: str_of(pipeline, "type").to_owned(),
        description: str_of(pipeline, "description").to_owned(),
        params: metadata["params"]
            .as_object()
            .map(template_params)
            .unwrap_or_default(),
        max_retries: metadata["maxRetries"]
            .as_u64()
            .and_then(|m| u32::try_from(m).ok()),
        attended: Some(!overnight && promptable),
        default_token_budget: budget,
        remote: metadata["trigger"] == json!("remote"),
        space: row.2.as_deref() == Some("shared"),
    })
}

/// `getPipelineManager().resume(id)` for a stored run, with no caller scope
/// (the deferred wake sweep, `wakeDeferredPipelines`): the run's own owner,
/// session and template, as [`resume`] uses them. Resolves when the resumed
/// walk ends, with its result.
///
/// # Errors
///
/// The run is gone or live, its template is gone, or the walk refused.
pub(crate) async fn resume_stored(state: &AppState, id: &str) -> Result<String, String> {
    let text = Refusal::text;
    let db = db(state).map_err(text)?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM pipelines p WHERE p.id = $1::uuid",
        pipeline_json()
    )))
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(pipeline) = row.as_deref().map(parse).transpose().map_err(text)? else {
        return Err(format!("Pipeline {id} not found."));
    };
    let manager = walker(state).map_err(text)?;
    let sp = Sp::new(state).await.map_err(text)?;
    #[allow(clippy::cast_possible_truncation)] // a configured token count
    let budget = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
    let cfg = resume_config(db, &pipeline, budget).await.map_err(text)?;
    let specs = match template_steps(db, &cfg.user_id, &cfg.type_).await {
        Ok(Some(steps)) => crate::agent_host::pipeline_effects::template_specs(db, &steps).await?,
        Ok(None) => return Err(format!("Pipeline template \"{}\" not found", cfg.type_)),
        Err(_) => return Err("pipeline template unreadable".into()),
    };
    manager
        .resume(&cfg, id, &specs, None, false)
        .await
        .map_err(|e| e.to_string())
}

/// `GET /api/pipelines/{id}`: the run, its graph, its plan and the cost line.
///
/// Known issue #10 (accepted deviation): Node answers a malformed or unknown
/// id with 200 `{error}` and, before its own id check, leaked the failed SQL.
/// Here a non-UUID id is 400 and a run the caller cannot see is 404; a
/// database error stays the generic 500 (`Failure::Internal`).
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    done(
        async {
            let w = who(&p)?;
            if !is_uuid(&id) {
                return refused(
                    StatusCode::BAD_REQUEST,
                    "Invalid pipeline id: expected a full UUID",
                );
            }
            let sp = Sp::new(&state).await?;
            let Some(pipeline) = find(sp.db, &w, &id).await? else {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            };
            if let Some(target) = q.get("text") {
                return full_text(sp.db, &id, target, &q).await;
            }
            let nodes: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
                node_json()
            )))
            .bind(&id)
            .fetch_all(sp.db)
            .await?;
            let nodes = parse_all(&nodes)?;
            let edges: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {EDGE_JSON} FROM pipeline_edges WHERE pipeline_id = $1::uuid ORDER BY ordinal"
            )))
            .bind(&id)
            .fetch_all(sp.db)
            .await?;
            let plan = plan_items(sp.db, &id).await?;
            let node_rows: Vec<NodeRow> = nodes
                .iter()
                .map(|n| NodeRow {
                    id: str_of(n, "id").to_owned(),
                    node_key: str_of(n, "nodeKey").to_owned(),
                    kind: str_of(n, "kind").to_owned(),
                    name: str_of(n, "name").to_owned(),
                    role: str_of(n, "role").to_owned(),
                    requires_approval: n["requiresApproval"].as_bool().unwrap_or_default(),
                    ordinal: 0,
                    visits: 0,
                    tokens_used: n["tokensUsed"].as_i64().unwrap_or_default(),
                    max_tokens: None,
                })
                .collect();
            let items: Vec<PlanItem> = plan
                .iter()
                .map(|i| PlanItem {
                    id: str_of(i, "id").to_owned(),
                    ordinal: 0,
                    title: String::new(),
                    detail: None,
                    acceptance: vec![],
                    status: str_of(i, "status").to_owned(),
                    completed: false,
                })
                .collect();
            #[allow(clippy::cast_possible_truncation)] // a configured token count
            let pool = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
            let mut budget = pipeline_budget(&pipeline["metadata"], &node_rows, &items, pool);
            let elapsed_ms: f64 = sqlx::query_scalar(
                "SELECT (extract(epoch FROM (COALESCE(completed_at, now()) - created_at)) * 1000)::float8
                   FROM pipelines WHERE id = $1::uuid",
            )
            .bind(&id)
            .fetch_one(sp.db)
            .await?;
            let hours = (elapsed_ms / 3_600_000.0).max(1.0 / 60.0);
            let spent = budget["spent"].as_f64().unwrap_or_default();
            if let Value::Object(m) = &mut budget {
                // `Math.round`.
                m.insert(
                    "spendPerHour".into(),
                    js::number((spent / hours + 0.5).floor()),
                );
            }
            Ok(Reply::ok(json!({
                "pipeline": pipeline,
                "nodes": nodes,
                "edges": parse_all(&edges)?,
                "plan": plan,
                "budget": budget,
                // Known issue #20: every item, uncapped, with progress totals.
                "planView": octipus_agent::work_plan::load_plan_view(sp.db, &id).await?,
                // Known issue #19: spend by token class and cost, with scope.
                "usage": octipus_agent::pipeline_budget::budget_report(sp.db, &id).await?,
            })))
        }
        .await,
    )
}

/// Known issue #53: `GET /api/pipelines/{id}?text=<node id or key | item
/// id>&offset=&limit=` returns one stage output or item result in full,
/// paged by characters, where status views show it clipped.
async fn full_text(
    db: &PgPool,
    pipeline: &str,
    target: &str,
    q: &std::collections::HashMap<String, String>,
) -> Out<Reply> {
    let text: Option<Option<String>> = sqlx::query_scalar(
        "SELECT output FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND (id::text = $2 OR node_key = $2)
         UNION ALL SELECT result FROM plan_items WHERE pipeline_id = $1::uuid AND id::text = $2 LIMIT 1",
    )
    .bind(pipeline)
    .bind(target)
    .fetch_optional(db)
    .await?;
    let Some(text) = text else {
        return refused(
            StatusCode::NOT_FOUND,
            "No stage output or item result with that id",
        );
    };
    let number = |k: &str, d: usize| match q.get(k) {
        None => Ok(d),
        Some(v) => v.parse::<usize>().map_err(|_| invalid()),
    };
    let page = text_page(
        text.as_deref().unwrap_or_default(),
        number("offset", 0)?,
        number("limit", TEXT_PAGE)?.clamp(1, TEXT_PAGE),
    );
    Ok(Reply::ok(json!({ "id": target, "page": page })))
}

/// Characters per full-text page at most.
const TEXT_PAGE: usize = 100_000;

/// One page of `text`: `offset`/`limit` in characters, `nextOffset` null on
/// the last page.
fn text_page(text: &str, offset: usize, limit: usize) -> Value {
    let total = text.chars().count();
    let start = offset.min(total);
    let page: String = text.chars().skip(start).take(limit).collect();
    let end = start + page.chars().count();
    json!({ "text": page, "offset": start, "total": total,
        "nextOffset": (end < total).then_some(end) })
}

/// `POST /api/pipelines/{id}/approve/{stageId}`: a pointer to the chat
/// approval route when the caller has a pending approval.
// ponytail: Node reads its in-memory waiters; the `agent_approvals` rows
// mirror them (`pending` while a waiter is open).
pub(crate) async fn approve(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, _stage)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return error("Pipeline not found");
            }
            let found: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM agent_approvals WHERE status = 'pending' AND ($1 OR user_id = $2::uuid))",
            )
            .bind(w.admin)
            .bind(&w.id)
            .fetch_one(db)
            .await?;
            if !found {
                return error("No pending approval found for this stage");
            }
            Ok(Reply::ok(
                json!({ "message": "Use POST /api/chat/approve with the requestId instead" }),
            ))
        }
        .await,
    )
}

/// `POST /api/pipelines/{id}/pause`: ask a running run to pause at its next
/// node boundary (the walker reads the flag from the row).
pub(crate) async fn pause(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id).await? else {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            };
            Ok(Reply::ok(if request_pause(db, &id).await.map_err(fail)? {
                json!({ "pausing": true, "message": "The pipeline will pause at the next node boundary." })
            } else {
                json!({
                    "pausing": false,
                    "message": format!("Pipeline is {}, not running.", str_of(&pipeline, "status")),
                })
            }))
        }
        .await,
    )
}

/// `POST /api/pipelines/{id}/resume`: the refusals, then the walk resumes in
/// the background.
pub(crate) async fn resume(
    state: State<Arc<AppState>>,
    p: Extension<Principal>,
    id: Path<String>,
    bytes: NodeBody,
) -> Result<Reply, Failure> {
    resume_as(state, p, id, bytes, false).await
}

/// [`resume`], for a caller nobody attends (a monitor wake) when
/// `unattended`: the walk then pauses at a quota or budget prompt instead of
/// asking. An approval step still waits, unless it sets
/// `autoApproveUnattended`.
pub(crate) async fn resume_as(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    NodeBody(bytes): NodeBody,
    unattended: bool,
) -> Result<Reply, Failure> {
    done(
        async {
            let mut body = if bytes.is_empty() {
                ResumeBody::default()
            } else {
                let v = serde_json::from_slice(&bytes)
                    .map(js::normalize)
                    .map_err(|_| invalid())?;
                resume_body(&v)?
            };
            body.unattended = unattended;
            let from = body.from_seq;
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id).await? else {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            };
            if body.item.is_some() || body.from_stage.is_some() || body.lanes.is_some() {
                return resume_targeted(&state, db, &pipeline, &id, body).await;
            }
            if let Some(seq) = from {
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid AND seq::float8 = $2)",
                )
                .bind(&id)
                .bind(seq)
                .fetch_one(db)
                .await?;
                if !exists {
                    return refused(StatusCode::NOT_FOUND, "Checkpoint not found");
                }
            }
            let status = str_of(&pipeline, "status");
            if matches!(status, "running" | "awaiting_approval") {
                return refused(StatusCode::CONFLICT, format!("Pipeline is {status}"));
            }
            let manager = walker(&state)?;
            let sp = Sp::new(&state).await?;
            #[allow(clippy::cast_possible_truncation)] // a configured token count
            let budget = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
            let mut cfg = resume_config(db, &pipeline, budget).await?;
            if unattended {
                cfg.attended = Some(false);
            }
            let db = db.clone();
            #[allow(clippy::cast_possible_truncation)] // an existing checkpoint's seq
            let from_seq = from.map(|f| f as i64);
            tokio::spawn(async move {
                let specs = match template_steps(&db, &cfg.user_id, &cfg.type_).await {
                    Ok(Some(steps)) => crate::agent_host::pipeline_effects::template_specs(&db, &steps).await,
                    Ok(None) => Err(format!("Pipeline template \"{}\" not found", cfg.type_)),
                    Err(_) => Err("pipeline template unreadable".into()),
                };
                let result = match specs {
                    Ok(specs) => manager.resume(&cfg, &id, &specs, from_seq, false).await.map_err(|e| e.to_string()),
                    Err(e) => Err(e),
                };
                if let Err(err) = result {
                    tracing::error!(%err, pipeline_id = id, "Resume failed");
                }
            });
            Ok(Reply::ok(json!({ "resuming": true, "fromSeq": from.map_or(Value::Null, js::number) })))
        }
        .await,
    )
}

/// The targeted resume (#35, #49): answered after the walker scheduled the
/// work, with the refusal reasons of what it did not resume.
async fn resume_targeted(
    state: &Arc<AppState>,
    db: &PgPool,
    pipeline: &Value,
    id: &str,
    body: ResumeBody,
) -> Out<Reply> {
    let manager = walker(state)?;
    let sp = Sp::new(state).await?;
    #[allow(clippy::cast_possible_truncation)] // a configured token count
    let budget = sp.number("agent.pipelineTokenBudget", DEFAULT_TOKEN_BUDGET) as i64;
    let mut cfg = resume_config(db, pipeline, budget).await?;
    if body.unattended {
        cfg.attended = Some(false);
    }
    let specs = match template_steps(db, &cfg.user_id, &cfg.type_).await? {
        Some(steps) => crate::agent_host::pipeline_effects::template_specs(db, &steps)
            .await
            .map_err(fail)?,
        None => {
            return refused(
                StatusCode::CONFLICT,
                format!("Pipeline template \"{}\" not found", cfg.type_),
            );
        }
    };
    if let Some(lanes) = &body.lanes {
        let report = manager
            .resume_lanes(&cfg, id, &specs, lanes)
            .await
            .map_err(fail)?;
        let resumed: Vec<&str> = report
            .iter()
            .filter(|r| r.resumed)
            .map(|r| r.item_id.as_str())
            .collect();
        let refused: Vec<Value> = report
            .iter()
            .filter(|r| !r.resumed)
            .map(|r| json!({ "itemId": r.item_id, "reason": r.reason }))
            .collect();
        return Ok(Reply::ok(
            json!({ "resumedLanes": resumed, "notResumed": refused }),
        ));
    }
    let status = str_of(pipeline, "status");
    if body.from_stage.is_some() && matches!(status, "running" | "awaiting_approval") {
        return refused(StatusCode::CONFLICT, format!("Pipeline is {status}"));
    }
    match manager
        .resume_target(
            &cfg,
            id,
            &specs,
            body.item.as_deref(),
            body.from_stage.as_deref(),
        )
        .await
    {
        Ok(message) => Ok(Reply::ok(json!({
            "resuming": true, "itemId": body.item, "fromStage": body.from_stage, "message": message,
        }))),
        Err(e) => refused(StatusCode::CONFLICT, e.to_string()),
    }
}

/// `PUT /api/pipelines/{id}/permission-profile`: save the owner's approved
/// repository scope without resuming the run.
pub(crate) async fn permission_profile(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["profile", "confirmed"])?;
            let (profile, _) = profile_body(&b)?;
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id)
                .await?
                .filter(|pipeline| str_of(pipeline, "userId") == w.id)
            else {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            };
            if !profile_valid(profile) {
                return refused(StatusCode::BAD_REQUEST, "Invalid run permission profile");
            }
            save_profile(&state, &p, &w, &pipeline, profile).await
        }
        .await,
    )
}

async fn save_profile(
    state: &AppState,
    principal: &Principal,
    who: &Who,
    pipeline: &Value,
    proposed: &Value,
) -> Out<Reply> {
    let sp = Sp::new(state).await?;
    let workspace = pipeline["workspaceId"].as_str();
    let session_id = str_of(pipeline, "sessionId");
    let Some(session) = super::sessions::find_any(sp.db, session_id)
        .await?
        .filter(|session| {
            session.user_id() == who.id
                && session.kind() != Some("room")
                && session.workspace_id() == workspace
        })
    else {
        return refused(StatusCode::NOT_FOUND, "Pipeline session not found");
    };
    if super::sessions::is_shared_workspace(sp.db, workspace).await? {
        return refused(
            StatusCode::FORBIDDEN,
            "Run-wide personal shell approval is unavailable in shared workspaces",
        );
    }
    let profile = complete_profile(proposed);
    assert_no_credential_templates([], Some(&profile)).map_err(fail)?;
    let extra = super::tools::workspace_config(&sp.settings().service).additional_paths;
    let repositories = std::iter::once(&profile["repoPath"])
        .chain(profile["repoPaths"].as_array().into_iter().flatten());
    let within_scope =
        match super::sessions::files::session_fs(state, principal, &session, &extra).await {
            Ok(fs) => repositories
                .filter_map(Value::as_str)
                .all(|repo| fs.resolve(repo).is_ok()),
            Err(_) => false,
        };
    if !within_scope {
        return refused(
            StatusCode::BAD_REQUEST,
            "A repository is outside the accessible workspace directories",
        );
    }
    let mut tx = sp.db.begin().await?;
    let id = str_of(pipeline, "id");
    let metadata: Option<String> = sqlx::query_scalar(
        "SELECT coalesce(p.metadata, '{}'::jsonb)::text
         FROM pipelines p JOIN sessions s ON s.id = p.session_id
         WHERE p.id = $1::uuid AND p.user_id = $2::uuid AND p.session_id = $3::uuid
           AND p.workspace_id IS NOT DISTINCT FROM $4::uuid
           AND p.status IN ('paused', 'stopped', 'failed')
           AND s.user_id = $2::uuid AND s.workspace_id IS NOT DISTINCT FROM p.workspace_id
           AND s.kind <> 'room'
           AND coalesce(nullif(s.context, 'null'::jsonb), '{}'::jsonb) = $5::jsonb
         FOR UPDATE OF p FOR SHARE OF s",
    )
    .bind(id)
    .bind(&who.id)
    .bind(session_id)
    .bind(workspace)
    .bind(session.context().to_string())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(metadata) = metadata else {
        return refused(
            StatusCode::CONFLICT,
            "Pause or stop the pipeline before changing its permissions",
        );
    };
    let mut metadata = parse(&metadata)?;
    let previous = &metadata["permissionProfile"];
    if previous["approvedBy"] != who.id || previous["profile"] != profile {
        let mut history = metadata["permissionProfileHistory"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !previous.is_null() {
            history.push(previous.clone());
        }
        history.drain(..history.len().saturating_sub(50));
        metadata["permissionProfileHistory"] = json!(history);
        metadata["permissionProfile"] = json!({
            "profile": profile, "repoPath": profile["repoPath"], "approvedBy": who.id,
            "approvedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "source": "owner_permission_settings",
        });
        sqlx::query(
            "UPDATE pipelines SET metadata = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(id)
        .bind(metadata.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Reply::ok(json!({ "saved": true, "profile": profile })))
}

pub(crate) fn complete_profile(proposed: &Value) -> Value {
    let mut profile = json!({
        "executionScope": "run", "repoPaths": [], "allowTimedOutCommands": false,
        "commands": [], "publicHosts": [], "packageManagers": [], "dockerProjects": [],
        "hostServices": false, "rememberDecisions": true, "overnight": false,
        "autoApproveGates": true, "allowCheckpointReplay": false,
    });
    if let Some(fields) = proposed.as_object() {
        for (key, value) in fields {
            profile[key] = value.clone();
        }
    }
    profile
}

/// `POST /api/pipelines/{id}/stop`: the stored stop, and the live walk of
/// this process cancelled.
pub(crate) async fn stop(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return error("Pipeline not found");
            }
            let actor = StopActor {
                user_id: w.id.clone(),
                event: "http_pipeline_stop".into(),
            };
            let stopped = match state.agents.get() {
                Some(host) => host.pipelines.stop(&id, Some(&actor)).await,
                None => stop_pipeline(db, &id, Some(&actor), || {}).await,
            }
            .map_err(fail)?;
            Ok(Reply::ok(json!({ "stopped": stopped })))
        }
        .await,
    )
}

// ── plan items ───────────────────────────────────────────────────────────

/// `GET /api/pipelines/{id}/plan`.
pub(crate) async fn plan(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return error("Pipeline not found");
            }
            Ok(Reply::ok(json!({ "plan": plan_items(db, &id).await? })))
        }
        .await,
    )
}

/// `POST /api/pipelines/{id}/plan`: append items after the last ordinal.
pub(crate) async fn add_items(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["items"])?;
            let Some(Value::Array(raw)) = b.get("items") else {
                return Err(invalid());
            };
            let mut items = Vec::with_capacity(raw.len());
            for item in raw {
                let item = item.as_object().ok_or_else(invalid)?;
                only(item, &["title", "detail", "acceptance"])?;
                let title = opt_string(item, "title")?.ok_or_else(invalid)?;
                let detail = opt_string(item, "detail")?;
                opt_strings(item, "acceptance")?;
                let acceptance = normalize_acceptance(item.get("acceptance"));
                items.push((title, detail, acceptance));
            }
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return error("Pipeline not found");
            }
            let start = plan_items(db, &id)
                .await?
                .iter()
                .filter_map(|i| i["ordinal"].as_i64())
                .fold(-1, i64::max)
                + 1;
            // Known issue #83: titles, details and acceptance criteria are
            // prose that may quote the vault syntax; Node refused it here.
            if items.is_empty() {
                return Ok(Reply::ok(json!({ "added": [] })));
            }
            let mut tx = db.begin().await?;
            let mut added = Vec::with_capacity(items.len());
            for (i, (title, detail, acceptance)) in (0_i64..).zip(&items) {
                let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
                    "INSERT INTO plan_items (pipeline_id, ordinal, title, detail, acceptance, created_by_user_id)
                     VALUES ($1::uuid, $2, $3, $4, $5::jsonb, $6::uuid) RETURNING {}",
                    item_json()
                )))
                .bind(&id)
                .bind(i32::try_from(start + i).map_err(fail)?)
                .bind(title)
                .bind(detail)
                .bind(acceptance.as_ref().map(|a| json!(a).to_string()))
                .bind(&w.id)
                .fetch_one(&mut *tx)
                .await?;
                added.push(parse(&row)?);
            }
            sync(&mut tx, &id).await?;
            tx.commit().await?;
            Ok(Reply::ok(json!({ "added": added })))
        }
        .await,
    )
}

/// The `PATCH` body of a plan item, checked against its schema.
struct ItemPatch {
    title: Option<String>,
    detail: Option<String>,
    acceptance: Option<Value>,
    ordinal: Option<f64>,
    status: Option<String>,
    parallel: Option<String>,
    depends_on: Option<Vec<String>>,
    /// `Some(None)`: `touches: null`.
    touches: Option<Value>,
}

fn item_patch(bytes: &Bytes) -> Out<ItemPatch> {
    let b = object(
        bytes,
        &[
            "title",
            "detail",
            "acceptance",
            "ordinal",
            "status",
            "parallel",
            "dependsOn",
            "touches",
        ],
    )?;
    let one_of = |key: &str, options: &[&str]| -> Out<Option<String>> {
        match opt_string(&b, key)? {
            Some(s) if !options.contains(&s.as_str()) => Err(invalid()),
            s => Ok(s),
        }
    };
    if !matches!(b.get("touches"), None | Some(Value::Null)) {
        opt_strings(&b, "touches")?;
    }
    opt_strings(&b, "acceptance")?;
    Ok(ItemPatch {
        title: opt_string(&b, "title")?,
        detail: opt_string(&b, "detail")?,
        acceptance: b.get("acceptance").cloned(),
        ordinal: opt_number(&b, "ordinal")?,
        status: one_of("status", &["pending", "skipped"])?,
        parallel: one_of("parallel", &["auto", "serial"])?,
        depends_on: opt_strings(&b, "dependsOn")?,
        touches: b.get("touches").cloned(),
    })
}

/// `PATCH /api/pipelines/{id}/plan/{itemId}`: edit an item, including the
/// user's lane overrides (recorded in the run log).
#[allow(clippy::too_many_lines)] // one port of one Node handler
pub(crate) async fn update_item(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, item_id)): Path<(String, String)>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let patch = item_patch(&bytes)?;
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id).await? else {
                return error("Pipeline not found");
            };
            let items = plan_items(db, &id).await?;
            if !items.iter().any(|i| str_of(i, "id") == item_id) {
                return error("Plan item not found");
            }
            let touches = match &patch.touches {
                None => None,
                Some(t) => match normalize_touches(Some(t)) {
                    Ok(t) => Some(t),
                    Err(e) => return error(e),
                },
            };
            if let Some(deps) = &patch.depends_on {
                let lists: Vec<Vec<String>> = items
                    .iter()
                    .map(|i| {
                        if str_of(i, "id") == item_id {
                            deps.clone()
                        } else {
                            i["dependsOn"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|d| d.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default()
                        }
                    })
                    .collect();
                let nodes: Vec<(&str, &str, &[String])> = items
                    .iter()
                    .zip(&lists)
                    .map(|(i, d)| (str_of(i, "id"), str_of(i, "title"), d.as_slice()))
                    .collect();
                if let Err(e) = check_dependencies(&nodes) {
                    return error(e);
                }
            }
            let acceptance = patch
                .acceptance
                .as_ref()
                .map(|a| normalize_acceptance(Some(a)).map_or(Value::Null, |list| json!(list)));
            // Title, detail and acceptance are prose that may quote the vault
            // syntax (known issue #83); lane fields are handed on.
            let check = json!([&touches, &patch.depends_on]);
            assert_no_credential_templates([], Some(&check)).map_err(fail)?;
            let mut tx = db.begin().await?;
            let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE plan_items SET
                    title = CASE WHEN $2 THEN $3 ELSE title END,
                    detail = CASE WHEN $4 THEN $5 ELSE detail END,
                    ordinal = CASE WHEN $6 THEN $7::text::integer ELSE ordinal END,
                    status = CASE WHEN $8 THEN $9::plan_item_status ELSE status END,
                    parallel = CASE WHEN $10 THEN $11 ELSE parallel END,
                    lane = CASE WHEN $10 AND $11 = 'auto' THEN lane - 'serial' ELSE lane END,
                    touches = CASE WHEN $12 THEN $13::jsonb ELSE touches END,
                    depends_on = CASE WHEN $14 THEN $15::jsonb ELSE depends_on END,
                    acceptance = CASE WHEN $16 THEN $17::jsonb ELSE acceptance END,
                    updated_at = now()
                  WHERE id = $1::uuid RETURNING {}",
                item_json()
            )))
            .bind(&item_id)
            .bind(patch.title.is_some())
            .bind(&patch.title)
            .bind(patch.detail.is_some())
            .bind(&patch.detail)
            .bind(patch.ordinal.is_some())
            .bind(patch.ordinal.map(js::number_to_string))
            .bind(patch.status.is_some())
            .bind(&patch.status)
            .bind(patch.parallel.is_some())
            .bind(&patch.parallel)
            .bind(touches.is_some())
            .bind(
                touches
                    .as_ref()
                    .and_then(|t| t.as_ref().map(|t| json!(t).to_string())),
            )
            .bind(patch.depends_on.is_some())
            .bind(patch.depends_on.as_ref().map(|d| json!(d).to_string()))
            .bind(acceptance.is_some())
            .bind(
                acceptance
                    .as_ref()
                    .filter(|a| !a.is_null())
                    .map(Value::to_string),
            )
            .fetch_optional(&mut *tx)
            .await?;
            let updated = row.as_deref().map(parse).transpose()?;
            if let Some(item) = &updated {
                if matches!(str_of(item, "status"), "done" | "skipped") {
                    clear_settled_environment_block(&mut tx, &id).await?;
                }
                sync(&mut tx, &id).await?;
            }
            tx.commit().await?;
            if touches.is_some() || patch.depends_on.is_some() || patch.parallel.is_some() {
                let mut payload = json!({
                    "pipelineId": id,
                    "itemId": item_id,
                    "decision": "user_override",
                    "by": w.id,
                });
                if let Some(t) = &touches {
                    payload["touches"] = json!(t);
                }
                if let Some(d) = &patch.depends_on {
                    payload["dependsOn"] = json!(d);
                }
                payload["parallel"] = json!(patch.parallel);
                record_lane_event(
                    db,
                    str_of(&pipeline, "sessionId"),
                    "plan_item",
                    &item_id,
                    &payload,
                )
                .await;
            }
            Ok(Reply::ok(json!({ "item": updated })))
        }
        .await,
    )
}

/// `clearSettledEnvironmentBlock`: an environment block on an item that is
/// now done or skipped no longer holds the run.
async fn clear_settled_environment_block(conn: &mut PgConnection, pipeline: &str) -> Out<()> {
    sqlx::query(
        "UPDATE pipelines SET metadata = metadata - 'environmentBlock'
          WHERE id = $1::uuid AND metadata ? 'environmentBlock'
            AND EXISTS (SELECT 1 FROM plan_items i WHERE i.pipeline_id = pipelines.id
                AND i.id::text = pipelines.metadata->'environmentBlock'->>'itemId'
                AND i.status IN ('done', 'skipped'))",
    )
    .bind(pipeline)
    .execute(conn)
    .await?;
    Ok(())
}

/// `DELETE /api/pipelines/{id}/plan/{itemId}`: only a pending item.
pub(crate) async fn delete_item(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, item_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return error("Pipeline not found");
            }
            let items = plan_items(db, &id).await?;
            let Some(item) = items.iter().find(|i| str_of(i, "id") == item_id) else {
                return error("Plan item not found");
            };
            let status = str_of(item, "status");
            if status != "pending" {
                return error(format!(
                    "Cannot delete a '{status}' item — mark it skipped instead."
                ));
            }
            let mut tx = db.begin().await?;
            let removed: Option<String> = sqlx::query_scalar(
                "DELETE FROM plan_items WHERE id = $1::uuid RETURNING pipeline_id::text",
            )
            .bind(&item_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(pipeline) = removed {
                sync(&mut tx, &pipeline).await?;
            }
            tx.commit().await?;
            Ok(Reply::ok(json!({ "deleted": true })))
        }
        .await,
    )
}

/// `scopeDecision` of `PATCH …/settings` (#39): `{itemId, keep, deferTo,
/// decision}`; the item's acceptance becomes `keep`, the rest moves to
/// `deferTo`.
async fn set_scope_decision(state: &AppState, p: &Principal, id: &str, d: &Value) -> Out<Reply> {
    let text = |k: &str| d.get(k).and_then(Value::as_str);
    let keep: Option<Vec<String>> = d
        .get("keep")
        .and_then(|k| serde_json::from_value(k.clone()).ok());
    let (Some(item), Some(defer_to), Some(decision), Some(keep)) =
        (text("itemId"), text("deferTo"), text("decision"), keep)
    else {
        return Err(invalid());
    };
    let w = who(p)?;
    let db = db(state)?;
    if find(db, &w, id).await?.is_none() {
        return error("Pipeline not found");
    }
    match octipus_agent::pipeline_scope::apply_scope_decision(
        db, id, item, &keep, defer_to, decision,
    )
    .await
    {
        Ok(record) => Ok(Reply::ok(json!({ "scopeDecision": record }))),
        Err(octipus_agent::pipeline_walk::PipelineError::Invalid(m)) => {
            refused(StatusCode::BAD_REQUEST, m)
        }
        Err(e) => Err(fail(e)),
    }
}

/// The run's repository checked for lanes: `Refused` names what is missing.
async fn usable_repository(state: &AppState, id: &str) -> Result<(), ProjectError> {
    use crate::project_folder::Use;
    match crate::project_folder::of_pipeline(state, id, Use::Lanes).await? {
        Some(_) => Ok(()),
        None => Err(ProjectError::Refused(format!(
            "{}: none is set. Set the run's repoPath, or keep maxParallelItems at 1.",
            octipus_agent::pipeline_lanes::NEEDS_REPOSITORY
        ))),
    }
}

fn bad_repository(why: ProjectError) -> Out<Reply> {
    match why {
        ProjectError::Refused(why) => refused(StatusCode::BAD_REQUEST, why),
        ProjectError::Failed(why) => Err(Refusal::Fail(Failure::internal(why))),
    }
}

/// `repoPath` of `PATCH …/settings` (#32): in the owner's folders, stored on the run as
/// `metadata.repoPath`; not while a stage is running.
async fn set_repository(state: &AppState, p: &Principal, id: &str, repo: &str) -> Out<Reply> {
    let w = who(p)?;
    let db = db(state)?;
    let Some(pipeline) = find(db, &w, id).await? else {
        return error("Pipeline not found");
    };
    if str_of(&pipeline, "status") == "running" {
        return refused(
            StatusCode::CONFLICT,
            "Pause the pipeline before changing its repository",
        );
    }
    let checked = crate::project_folder::run_repository(
        state,
        str_of(&pipeline, "userId"),
        pipeline["workspaceId"].as_str(),
        str_of(&pipeline, "sessionId"),
        repo,
        crate::project_folder::Use::Lanes,
    )
    .await;
    let canonical = match checked {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(why) => return bad_repository(why),
    };
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(coalesce(metadata, '{}'::jsonb), '{repoPath}', to_jsonb($2::text)),
           updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(&canonical)
    .execute(db)
    .await?;
    Ok(Reply::ok(json!({ "repoPath": canonical })))
}

/// `PATCH /api/pipelines/{id}/settings`: the lane count, read by the walker
/// every round.
pub(crate) async fn settings(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(
                &bytes,
                &["maxParallelItems", "tokenBudget", "runDecision", "repoPath", "scopeDecision"],
            )?;
            // Known issue #39: the owner's partial close of one item.
            if let Some(d) = b.get("scopeDecision") {
                if b.len() != 1 {
                    return Err(invalid());
                }
                return set_scope_decision(&state, &p, &id, d).await;
            }
            // Known issue #32: the run's repository, set explicitly.
            if let Some(repo) = b.get("repoPath") {
                let Some(repo) = repo.as_str().filter(|_| b.len() == 1) else {
                    return Err(invalid());
                };
                return set_repository(&state, &p, &id, repo).await;
            }
            // Known issue #17: a standing user decision for the whole run.
            if let Some(d) = b.get("runDecision") {
                let text = d.get("text").and_then(Value::as_str);
                let scope = d.get("scope").and_then(Value::as_str);
                if b.len() != 1 || text.is_none() || d.get("scope").is_some_and(|s| !s.is_string()) {
                    return Err(invalid());
                }
                let w = who(&p)?;
                let db = db(&state)?;
                if find(db, &w, &id).await?.is_none() {
                    return error("Pipeline not found");
                }
                let text = text.unwrap_or_default();
                return match octipus_agent::pipeline_walk::record_run_decision(db, &id, text, scope, &w.id)
                    .await
                {
                    Ok(decision) => Ok(Reply::ok(json!({ "runDecision": decision }))),
                    Err(octipus_agent::pipeline_walk::PipelineError::Invalid(m)) => {
                        refused(StatusCode::BAD_REQUEST, m)
                    }
                    Err(e) => Err(fail(e)),
                };
            }
            // Known issue #6: the token pool changes live, in any status.
            if let Some(budget) = opt_number(&b, "tokenBudget")? {
                if b.contains_key("maxParallelItems") || budget.fract() != 0.0 || budget < 0.0 {
                    return Err(invalid());
                }
                let w = who(&p)?;
                let db = db(&state)?;
                if find(db, &w, &id).await?.is_none() {
                    return error("Pipeline not found");
                }
                #[allow(clippy::cast_possible_truncation)] // integral, checked above
                let budget = budget as i64;
                return match octipus_agent::pipeline_walk::set_token_budget(db, &id, budget).await {
                    Ok(spent) => Ok(Reply::ok(json!({ "tokenBudget": budget, "spent": spent }))),
                    Err(octipus_agent::pipeline_walk::PipelineError::Invalid(m)) => {
                        refused(StatusCode::BAD_REQUEST, m)
                    }
                    Err(e) => Err(fail(e)),
                };
            }
            let max = opt_number(&b, "maxParallelItems")?
                .filter(|n| n.fract() == 0.0 && (1.0..=32.0).contains(n))
                .ok_or_else(invalid)?;
            #[allow(clippy::cast_possible_truncation)] // 1..=32
            let max = max as i32;
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id).await? else {
                return error("Pipeline not found");
            };
            // #32: lanes need the run's repository; refuse the raise now
            // instead of pausing the run at its next round.
            if max > 1
                && let Err(why) = usable_repository(&state, &id).await
            {
                return bad_repository(why);
            }
            sqlx::query(
                "UPDATE pipelines SET max_parallel_items = $2, updated_at = now() WHERE id = $1::uuid",
            )
            .bind(&id)
            .bind(max)
            .execute(db)
            .await?;
            let payload = json!({
                "pipelineId": id,
                "decision": "user_override",
                "by": w.id,
                "maxParallelItems": max,
                "previous": pipeline["maxParallelItems"],
            });
            record_lane_event(db, str_of(&pipeline, "sessionId"), "pipeline", &id, &payload).await;
            Ok(Reply::ok(json!({ "maxParallelItems": max })))
        }
        .await,
    )
}

// ── checkpoints ──────────────────────────────────────────────────────────

/// `GET /api/pipelines/{id}/checkpoints`: newest first, the state whole.
pub(crate) async fn checkpoints(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if find(db, &w, &id).await?.is_none() {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            }
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid ORDER BY seq DESC LIMIT 100",
                checkpoint_json()
            )))
            .bind(&id)
            .fetch_all(db)
            .await?;
            Ok(Reply::ok(json!({ "checkpoints": parse_all(&rows)? })))
        }
        .await,
    )
}

/// `PATCH /api/pipelines/{id}/checkpoints/{seq}`: rewrite what the next node
/// reads (`previousOutput`) of a run that is not running.
pub(crate) async fn edit_checkpoint(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, seq)): Path<(String, String)>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["previousOutput"])?;
            let output = opt_string(&b, "previousOutput")?.ok_or_else(invalid)?;
            let w = who(&p)?;
            let db = db(&state)?;
            let Some(pipeline) = find(db, &w, &id).await? else {
                return refused(StatusCode::NOT_FOUND, "Pipeline not found");
            };
            if str_of(&pipeline, "status") == "running" {
                return refused(
                    StatusCode::CONFLICT,
                    "Pause the pipeline before editing its state.",
                );
            }
            // `Number(params.seq)` must be an integer.
            let Some(seq) = js::string_to_number(&seq).filter(|n| n.is_finite() && n.fract() == 0.0)
            else {
                return refused(StatusCode::BAD_REQUEST, "Checkpoint seq must be an integer.");
            };
            let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE pipeline_checkpoints SET state = state || jsonb_build_object('previousOutput', $3::text)
                  WHERE pipeline_id = $1::uuid AND seq::float8 = $2 RETURNING {}",
                checkpoint_json()
            )))
            .bind(&id)
            .bind(seq)
            .bind(&output)
            .fetch_optional(db)
            .await?;
            match row {
                None => refused(StatusCode::NOT_FOUND, "Checkpoint not found"),
                Some(row) => Ok(Reply::ok(json!({ "checkpoint": parse(&row)? }))),
            }
        }
        .await,
    )
}

// ── templates (recipes) ──────────────────────────────────────────────────

/// `listAvailableTemplates(userId)`: the caller's recipes, the presets and
/// the global ones, in table order.
async fn available_templates(db: &PgPool, user: Option<&str>) -> Out<Vec<Value>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('id', id, 'name', name, 'description', description,
                'stageCount', jsonb_array_length(steps), 'isPreset', is_preset)::text
           FROM pipeline_templates
          WHERE ($1::uuid IS NOT NULL AND user_id = $1::uuid) OR is_preset OR user_id IS NULL",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    parse_all(&rows)
}

/// `GET /api/pipelines/types`.
pub(crate) async fn types(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            Ok(Reply::ok(
                json!({ "types": available_templates(db(&state)?, Some(&w.id)).await? }),
            ))
        }
        .await,
    )
}

/// `GET /api/pipelines/templates`: presets first, newest first.
pub(crate) async fn templates(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM pipeline_templates
                  WHERE user_id = $1::uuid OR is_preset OR user_id IS NULL
                  ORDER BY is_preset DESC, created_at DESC",
                template_json()
            )))
            .bind(&w.id)
            .fetch_all(db(&state)?)
            .await?;
            Ok(Reply::ok(json!({ "templates": parse_all(&rows)? })))
        }
        .await,
    )
}

/// `recipeStepBodySchema`, mapped as `toStepConfig` stores it.
fn step_config(v: &Value) -> Out<Map<String, Value>> {
    let s = v.as_object().ok_or_else(invalid)?;
    only(
        s,
        &[
            "name",
            "description",
            "topic",
            "toolIds",
            "requiresApproval",
            "promptTemplate",
            "stageType",
            "maxRetries",
            "retryTargetStage",
            "loopOverPlan",
            "producesPlan",
            "maxPlanItems",
            "skillIds",
            "autoSkills",
            "autoApproveUnattended",
            "humanFields",
        ],
    )?;
    let name = opt_string(s, "name")?.ok_or_else(invalid)?;
    let stage_type = opt_string(s, "stageType")?;
    if stage_type
        .as_deref()
        .is_some_and(|t| !matches!(t, "standard" | "qa_validation" | "human_input"))
    {
        return Err(invalid());
    }
    if let Some(fields) = s.get("humanFields") {
        let fields = fields.as_array().ok_or_else(invalid)?;
        for f in fields {
            let f = f.as_object().ok_or_else(invalid)?;
            only(f, &["key", "label", "options"])?;
            opt_string(f, "key")?.ok_or_else(invalid)?;
            opt_string(f, "label")?.ok_or_else(invalid)?;
            opt_strings(f, "options")?;
        }
    }
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(v) = value {
            out.insert(key.into(), v);
        }
    };
    put(
        "description",
        opt_string(s, "description")?.map(Value::from),
    );
    put(
        "topic",
        Some(json!(opt_string(s, "topic")?.unwrap_or_default())),
    );
    put(
        "toolIds",
        Some(json!(opt_strings(s, "toolIds")?.unwrap_or_default())),
    );
    put(
        "requiresApproval",
        Some(json!(opt_bool(s, "requiresApproval")?.unwrap_or(false))),
    );
    put(
        "promptTemplate",
        opt_string(s, "promptTemplate")?.map(Value::from),
    );
    put("stageType", stage_type.map(Value::from));
    for key in ["maxRetries", "retryTargetStage"] {
        put(key, opt_number(s, key)?.map(js::number));
    }
    for key in ["loopOverPlan", "producesPlan"] {
        put(key, opt_bool(s, key)?.map(Value::from));
    }
    put(
        "maxPlanItems",
        opt_number(s, "maxPlanItems")?.map(js::number),
    );
    put(
        "skillIds",
        opt_strings(s, "skillIds")?
            .filter(|l| !l.is_empty())
            .map(|l| json!(l)),
    );
    for key in ["autoSkills", "autoApproveUnattended"] {
        put(key, opt_bool(s, key)?.map(Value::from));
    }
    put("humanFields", s.get("humanFields").cloned());
    Ok(out)
}

/// `recipeParamBodySchema` (the deep checks are `parameter_defs`).
fn param_body(v: &Value) -> Out<()> {
    let p = v.as_object().ok_or_else(invalid)?;
    only(
        p,
        &[
            "key",
            "description",
            "inputType",
            "requirement",
            "default",
            "options",
        ],
    )?;
    for key in ["key", "inputType", "requirement"] {
        opt_string(p, key)?.ok_or_else(invalid)?;
    }
    opt_string(p, "description")?;
    opt_string(p, "default")?;
    opt_strings(p, "options")?;
    Ok(())
}

/// The `{ name, description?, steps?, parameters? }` body of a recipe write.
struct RecipeBody {
    name: String,
    description: Option<String>,
    steps: Vec<Map<String, Value>>,
    parameters: Vec<Value>,
}

fn recipe_body(bytes: &Bytes) -> Out<RecipeBody> {
    let b = object(bytes, &["name", "description", "steps", "parameters"])?;
    let name = opt_string(&b, "name")?.ok_or_else(invalid)?;
    let description = opt_string(&b, "description")?;
    let steps = match b.get("steps") {
        None => vec![],
        Some(Value::Array(a)) => a.iter().map(step_config).collect::<Out<Vec<_>>>()?,
        _ => return Err(invalid()),
    };
    let parameters = match b.get("parameters") {
        None => vec![],
        Some(Value::Array(a)) => {
            for p in a {
                param_body(p)?;
            }
            a.clone()
        }
        _ => return Err(invalid()),
    };
    Ok(RecipeBody {
        name,
        description,
        steps,
        parameters,
    })
}

/// `describePlanLoops`: maximal runs of consecutive `loopOverPlan` steps.
fn plan_loops(steps: &[Map<String, Value>]) -> Vec<(usize, usize)> {
    let loops_over = |s: &Map<String, Value>| s.get("loopOverPlan").is_some_and(js::truthy);
    let mut loops = vec![];
    let mut i = 0;
    while i < steps.len() {
        if loops_over(&steps[i]) {
            let start = i;
            while i + 1 < steps.len() && loops_over(&steps[i + 1]) {
                i += 1;
            }
            loops.push((start, i));
        }
        i += 1;
    }
    loops
}

/// `validatePipelineStages` (src/core/agent/pipeline-validation.ts).
#[allow(clippy::cast_precision_loss)] // stage indices
fn stage_errors(steps: &[Map<String, Value>]) -> Vec<String> {
    let mut errors = vec![];
    if steps.is_empty() {
        errors.push("Pipeline must have at least one stage.".to_owned());
    }
    let text = |s: &Map<String, Value>, k: &str| {
        s.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default()
    };
    let truthy = |s: &Map<String, Value>, k: &str| s.get(k).is_some_and(js::truthy);
    for (i, s) in steps.iter().enumerate() {
        let n = i + 1;
        if js::trim(&text(s, "name")).is_empty() {
            errors.push(format!("Stage {n}: name is required."));
        }
        let stage_type = text(s, "stageType");
        if js::trim(&text(s, "topic")).is_empty() && stage_type != "human_input" {
            errors.push(format!("Stage {n}: topic is required."));
        }
        if stage_type == "qa_validation" {
            match s.get("retryTargetStage").and_then(Value::as_f64) {
                None => errors.push(format!("Stage {n} (QA): retryTargetStage is required.")),
                Some(t) if t < 0.0 || t >= i as f64 => errors.push(format!(
                    "Stage {n} (QA): retry target {} must be an earlier stage (1..{i}).",
                    js::number_to_string(t + 1.0)
                )),
                Some(_) => {}
            }
            if s.get("maxRetries")
                .and_then(Value::as_f64)
                .is_some_and(|m| m < 1.0)
            {
                errors.push(format!("Stage {n} (QA): maxRetries must be ≥ 1."));
            }
        }
        if truthy(s, "autoApproveUnattended") && !truthy(s, "requiresApproval") {
            errors.push(format!("Stage {n}: \"approve automatically when no one is watching\" only applies to a step that asks for approval."));
        }
        if let Some(max) = s.get("maxPlanItems").filter(|v| !v.is_null()) {
            if !truthy(s, "loopOverPlan") {
                errors.push(format!("Stage {n}: a plan item limit only applies to a step that repeats for each plan item."));
            } else if !max.as_f64().is_some_and(|m| m.fract() == 0.0 && m >= 1.0) {
                errors.push(format!(
                    "Stage {n}: the plan item limit must be a whole number ≥ 1."
                ));
            }
        }
    }
    for (start, end) in plan_loops(steps) {
        for (i, s) in steps.iter().enumerate().take(end + 1).skip(start) {
            let Some(target) = s.get("retryTargetStage").and_then(Value::as_f64) else {
                continue;
            };
            if text(s, "stageType") != "qa_validation" || target >= i as f64 || target < 0.0 {
                continue;
            }
            if target < start as f64 {
                errors.push(format!(
                    "Stage {} (QA) repeats for each plan item, so its retry target must be a step of the same plan loop (stages {}–{}), not stage {}.",
                    i + 1,
                    start + 1,
                    end + 1,
                    js::number_to_string(target + 1.0)
                ));
            }
        }
    }
    errors
}

/// `recipeStepRoleErrors`: a worker step names a registered role.
async fn role_errors(db: &PgPool, steps: &[Map<String, Value>]) -> Out<Vec<String>> {
    let mut errors = vec![];
    for (i, s) in steps.iter().enumerate() {
        let topic = s.get("topic").and_then(Value::as_str).unwrap_or_default();
        if s.get("stageType").and_then(Value::as_str) == Some("human_input")
            || js::trim(topic).is_empty()
        {
            continue;
        }
        if super::roles::is_registered_role(db, topic).await? {
            continue;
        }
        errors.push(if super::roles::is_lane_name(topic) {
            format!(
                "Stage {}: '{topic}' is a model lane, not a role; pick the role that does this step.",
                i + 1
            )
        } else {
            format!("Stage {}: '{topic}' is not a registered role.", i + 1)
        });
    }
    Ok(errors)
}

/// `validateRecipeParameterDefs` then `validateRecipeParameterRefs`.
// ponytail: a definition zod refuses is reported in one line, not as zod's
// JSON issue list; the refusal (status, field) is the same. Upgrade path:
// render the zod v4 issues if a client ever parses them.
// Returns the definitions as zod outputs them: unknown keys dropped.
fn parameter_errors(steps: &[Map<String, Value>], defs: &[Value]) -> Result<Vec<Value>, String> {
    static KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_]*$")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    static REF: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\{\{\s*param\.([a-zA-Z_][a-zA-Z0-9_]*)\s*\}\}")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    let mut keys: Vec<&str> = vec![];
    let mut out = Vec::with_capacity(defs.len());
    for (i, d) in defs.iter().enumerate() {
        let Some(o) = d.as_object() else {
            return Err(format!("[{i}]: Invalid input: expected object"));
        };
        let field = |k: &str| o.get(k).and_then(Value::as_str);
        let wrong = |k: &str, ok: fn(&Value) -> bool| o.get(k).is_some_and(|v| !ok(v));
        let key = field("key").unwrap_or_default();
        if !KEY.is_match(key) {
            return Err(format!(
                "[{i}].key: key must be a valid identifier (letters, digits, underscore)"
            ));
        }
        if wrong("description", Value::is_string) {
            return Err(format!("[{i}].description: Invalid input: expected string"));
        }
        if !matches!(
            field("inputType"),
            Some("string" | "number" | "boolean" | "date" | "select")
        ) {
            return Err(format!("[{i}].inputType: Invalid option"));
        }
        if !matches!(
            field("requirement"),
            Some("required" | "optional" | "user_prompt")
        ) {
            return Err(format!("[{i}].requirement: Invalid option"));
        }
        if wrong("default", Value::is_string) {
            return Err(format!("[{i}].default: Invalid input: expected string"));
        }
        if wrong("options", |v| {
            v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        }) {
            return Err(format!(
                "[{i}].options: Invalid input: expected array of strings"
            ));
        }
        if field("inputType") == Some("select")
            && d.get("options")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            return Err(format!(
                "[{i}]: a select parameter must define non-empty options"
            ));
        }
        if keys.contains(&key) {
            return Err(format!("duplicate recipe parameter key: {key}"));
        }
        keys.push(key);
        out.push(Value::Object(
            [
                "key",
                "description",
                "inputType",
                "requirement",
                "default",
                "options",
            ]
            .into_iter()
            .filter_map(|k| o.get(k).map(|v| (k.to_owned(), v.clone())))
            .collect(),
        ));
    }
    for s in steps {
        for field in ["promptTemplate", "verifyCommand"] {
            let Some(template) = s.get(field).and_then(Value::as_str) else {
                continue;
            };
            for m in REF.captures_iter(template) {
                let key = m.get(1).map_or("", |k| k.as_str());
                if !keys.contains(&key) {
                    let name = s.get("name").and_then(Value::as_str).unwrap_or_default();
                    return Err(format!(
                        "stage \"{name}\" references undeclared recipe parameter \"{{{{param.{key}}}}}\"; declare it in the recipe's parameters or fix the typo"
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// The checks of a recipe write, in Node's order: stages and roles, then
/// parameters. `Err` is the `{ error }` to answer.
async fn recipe_errors(db: &PgPool, r: &RecipeBody) -> Out<Result<(), String>> {
    let mut errors = stage_errors(&r.steps);
    errors.extend(role_errors(db, &r.steps).await?);
    if !errors.is_empty() {
        return Ok(Err(errors.join(" ")));
    }
    Ok(parameter_errors(&r.steps, &r.parameters)
        .map(drop)
        .map_err(|e| format!("Invalid recipe parameters: {e}")))
}

/// `POST /api/pipelines/templates`.
pub(crate) async fn create_template(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let r = recipe_body(&bytes)?;
            let w = who(&p)?;
            let db = db(&state)?;
            if let Err(e) = recipe_errors(db, &r).await? {
                return error(e);
            }
            let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
                "INSERT INTO pipeline_templates (user_id, name, description, steps, parameters)
                 VALUES ($1::uuid, $2, $3, $4::jsonb, $5::jsonb) RETURNING {}",
                template_json()
            )))
            .bind(&w.id)
            .bind(&r.name)
            .bind(&r.description)
            .bind(json!(r.steps).to_string())
            .bind(json!(r.parameters).to_string())
            .fetch_one(db)
            .await?;
            Ok(Reply::ok(parse(&row)?))
        }
        .await,
    )
}

/// `findOwnedTemplateById`: presets and other users' recipes are read-only
/// (an admin may change any).
async fn owned_template(db: &PgPool, w: &Who, id: &str) -> Out<bool> {
    if !is_uuid(id) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pipeline_templates WHERE id = $1::uuid AND ($2 OR user_id = $3::uuid))",
    )
    .bind(id)
    .bind(w.admin)
    .bind(&w.id)
    .fetch_one(db)
    .await?)
}

/// `PUT /api/pipelines/templates/{id}`.
pub(crate) async fn update_template(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let r = recipe_body(&bytes)?;
            let w = who(&p)?;
            let db = db(&state)?;
            if !owned_template(db, &w, &id).await? {
                return error("Template not found");
            }
            if let Err(e) = recipe_errors(db, &r).await? {
                return error(e);
            }
            // Drizzle's `.set` skips an absent description: keep the stored one.
            let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE pipeline_templates SET name = $2, description = COALESCE($3, description), steps = $4::jsonb,
                    parameters = $5::jsonb, updated_at = now()
                  WHERE id = $1::uuid RETURNING {}",
                template_json()
            )))
            .bind(&id)
            .bind(&r.name)
            .bind(&r.description)
            .bind(json!(r.steps).to_string())
            .bind(json!(r.parameters).to_string())
            .fetch_optional(db)
            .await?;
            match row {
                None => error("Template not found"),
                Some(row) => Ok(Reply::ok(parse(&row)?)),
            }
        }
        .await,
    )
}

/// `DELETE /api/pipelines/templates/{id}`.
pub(crate) async fn delete_template(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let db = db(&state)?;
            if !owned_template(db, &w, &id).await? {
                return error("Template not found");
            }
            let deleted = sqlx::query("DELETE FROM pipeline_templates WHERE id = $1::uuid")
                .bind(&id)
                .execute(db)
                .await?
                .rows_affected();
            Ok(Reply::ok(json!({ "deleted": deleted > 0 })))
        }
        .await,
    )
}

/// `GET /api/pipelines/templates/{id}/export`: `exportRecipe`, by id or
/// name, within the caller's recipes, presets and global ones.
pub(crate) async fn export_template(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let w = who(&p)?;
            let row: Option<(String, Option<String>, String, String)> = sqlx::query_as(
                "SELECT name, description, steps::text, parameters::text FROM pipeline_templates
                  WHERE (name = $1 OR ($3 AND id::text = lower($1)))
                    AND (user_id = $2::uuid OR is_preset OR user_id IS NULL)
                  LIMIT 1",
            )
            .bind(&id)
            .bind(&w.id)
            .bind(is_uuid(&id))
            .fetch_optional(db(&state)?)
            .await?;
            let Some((name, description, steps, parameters)) = row else {
                return refused(StatusCode::NOT_FOUND, format!("Recipe \"{id}\" not found"));
            };
            let payload = json!({
                "octipusRecipe": 1,
                "name": name,
                "description": description,
                "steps": parse(&steps)?,
                "parameters": parse(&parameters)?,
            });
            let recipe = serde_json::to_string_pretty(&payload).map_err(fail)?;
            Ok(Reply::ok(json!({ "recipe": recipe })))
        }
        .await,
    )
}

/// A parsed recipe export: name, description, steps, parameters.
type Recipe = (String, Value, Vec<Map<String, Value>>, Vec<Value>);

/// `parseRecipeExport`: the envelope, each step's name and topic, the
/// parameters. `Err` is the message Node throws.
fn parse_recipe(text: &str) -> Result<Recipe, String> {
    let parsed: Value = serde_json::from_str(text)
        .map(js::normalize)
        .map_err(|_| "invalid recipe JSON".to_owned())?;
    let envelope = || {
        "not a valid octipus recipe export (expected { octipusRecipe: 1, name, steps })".to_owned()
    };
    let o = parsed.as_object().ok_or_else(envelope)?;
    let (Some(1.0), Some(name), Some(steps)) = (
        o.get("octipusRecipe").and_then(Value::as_f64),
        o.get("name").and_then(Value::as_str),
        o.get("steps").and_then(Value::as_array),
    ) else {
        return Err(envelope());
    };
    let mut maps = Vec::with_capacity(steps.len());
    for (i, step) in steps.iter().enumerate() {
        match step.as_object() {
            Some(s)
                if s.get("name").is_some_and(Value::is_string)
                    && s.get("topic").is_some_and(Value::is_string) =>
            {
                maps.push(s.clone());
            }
            _ => {
                return Err(format!(
                    "recipe step {i} is malformed (name and topic must be strings)"
                ));
            }
        }
    }
    let parameters = match o.get("parameters") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err("[]: expected array".to_owned()),
    };
    let parameters = parameter_errors(&maps, &parameters)?;
    let description = o.get("description").cloned().unwrap_or(Value::Null);
    Ok((name.to_owned(), description, maps, parameters))
}

/// `POST /api/pipelines/templates/import`: a shared recipe as the caller's
/// new template, its name suffixed on a clash with one of theirs.
pub(crate) async fn import_template(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    NodeBody(bytes): NodeBody,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["recipe"])?;
            let text = opt_string(&b, "recipe")?.ok_or_else(invalid)?;
            let w = who(&p)?;
            let db = db(&state)?;
            let (name, description, steps, parameters) = match parse_recipe(&text) {
                Ok(r) => r,
                Err(e) => return refused(StatusCode::BAD_REQUEST, e),
            };
            let roles = role_errors(db, &steps).await?;
            if !roles.is_empty() {
                return refused(StatusCode::BAD_REQUEST, roles.join(" "));
            }
            let taken: Vec<String> =
                sqlx::query_scalar("SELECT name FROM pipeline_templates WHERE user_id = $1::uuid")
                    .bind(&w.id)
                    .fetch_all(db)
                    .await?;
            let mut chosen = name.clone();
            let mut n = 2;
            while taken.contains(&chosen) {
                chosen = format!("{name} ({n})");
                n += 1;
            }
            let created: (String, String) = sqlx::query_as(
                "INSERT INTO pipeline_templates (user_id, name, description, is_preset, steps, parameters)
                 VALUES ($1::uuid, $2, $3, false, $4::jsonb, $5::jsonb) RETURNING id::text, name",
            )
            .bind(&w.id)
            .bind(&chosen)
            .bind(description.as_str())
            .bind(json!(steps).to_string())
            .bind(json!(parameters).to_string())
            .fetch_one(db)
            .await?;
            Ok(Reply::ok(json!({ "id": created.0, "name": created.1 })))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    /// Known issue #53: a 20 kB stage output read page by page comes back
    /// whole and unchanged.
    #[test]
    fn full_text_pages_return_a_20kb_output_unchanged_issue53() {
        let text: String = (0..20_000)
            .map(|i| if i % 97 == 0 { 'é' } else { 'x' })
            .collect();
        let (mut got, mut offset) = (String::new(), 0);
        loop {
            let page = text_page(&text, offset, 7_000);
            assert_eq!(page["total"], 20_000);
            got.push_str(page["text"].as_str().unwrap());
            match page["nextOffset"].as_u64() {
                Some(n) => offset = usize::try_from(n).unwrap(),
                None => break,
            }
        }
        assert_eq!(got, text);
        assert_eq!(text_page(&text, 99_999, 10)["text"], "");
    }

    use super::*;

    fn steps(v: Value) -> Vec<Map<String, Value>> {
        match v {
            Value::Array(a) => a
                .into_iter()
                .filter_map(|s| match s {
                    Value::Object(m) => Some(m),
                    _ => None,
                })
                .collect(),
            _ => vec![],
        }
    }

    #[test]
    fn stage_errors_match_node_messages() {
        let s = steps(
            json!([{ "name": "Gate", "topic": "", "stageType": "qa_validation", "retryTargetStage": 9 }]),
        );
        assert_eq!(
            stage_errors(&s).join(" "),
            "Stage 1: topic is required. Stage 1 (QA): retry target 10 must be an earlier stage (1..0)."
        );
        assert_eq!(
            stage_errors(&[]),
            ["Pipeline must have at least one stage."]
        );
        let looped = steps(json!([
            { "name": "a", "topic": "t" },
            { "name": "b", "topic": "t", "loopOverPlan": true },
            { "name": "c", "topic": "t", "loopOverPlan": true, "stageType": "qa_validation", "retryTargetStage": 0 },
        ]));
        assert_eq!(
            stage_errors(&looped),
            [
                "Stage 3 (QA) repeats for each plan item, so its retry target must be a step of the same plan loop (stages 2–3), not stage 1."
            ]
        );
    }

    #[test]
    fn parameters_check_keys_duplicates_and_references() {
        let s = steps(json!([{ "name": "Plan", "promptTemplate": "Do {{ param.goal }}" }]));
        let def =
            |key: &str| json!({ "key": key, "inputType": "string", "requirement": "required" });
        assert_eq!(parameter_errors(&s, &[def("goal")]), Ok(vec![def("goal")]));
        assert_eq!(
            parameter_errors(&s, &[def("goal"), def("goal")]),
            Err("duplicate recipe parameter key: goal".into())
        );
        assert!(parameter_errors(&s, &[def("Bad Key")]).is_err());
        let with = |k: &str, v: Value| {
            let mut d = def("goal");
            d[k] = v;
            d
        };
        for (k, v) in [
            ("description", json!(1)),
            ("default", json!(false)),
            ("options", json!("a")),
            ("options", json!([1])),
            ("description", Value::Null),
        ] {
            assert!(parameter_errors(&s, &[with(k, v)]).is_err(), "{k}");
        }
        assert!(parameter_errors(&s, &[json!("goal")]).is_err());
        assert_eq!(
            parameter_errors(&s, &[with("extra", json!(1))]),
            Ok(vec![def("goal")])
        );
        assert_eq!(
            parameter_errors(&s, &[]),
            Err("stage \"Plan\" references undeclared recipe parameter \"{{param.goal}}\"; declare it in the recipe's parameters or fix the typo".into())
        );
    }

    #[test]
    fn recipe_envelope_and_profile_schema() {
        assert_eq!(
            parse_recipe("not json").err().as_deref(),
            Some("invalid recipe JSON")
        );
        assert!(
            parse_recipe(r#"{"format":"other"}"#)
                .unwrap_err()
                .starts_with("not a valid")
        );
        assert_eq!(
            parse_recipe(r#"{"octipusRecipe":1,"name":"x","steps":[{"name":"a"}]}"#)
                .err()
                .as_deref(),
            Some("recipe step 0 is malformed (name and topic must be strings)")
        );
        assert!(parse_recipe(r#"{"octipusRecipe":1,"name":"x","steps":[]}"#).is_ok());
        assert!(!profile_valid(&json!({})));
        assert!(!profile_valid(&json!({ "commands": "all" })));
        assert!(profile_valid(
            &json!({ "repoPath": "/r", "publicHosts": ["a.example"] })
        ));
        assert!(!profile_valid(&json!({ "repoPath": "/r", "extra": true })));
        assert!(!profile_valid(
            &json!({ "repoPath": "/r", "packageManagers": ["cargo"] })
        ));
    }

    #[test]
    fn permission_profile_collection_limits_and_confirmation_are_exact() {
        for (key, limit, value) in [
            ("repoPaths", 30, "/r"),
            ("commands", 100, "cargo test"),
            ("publicHosts", 30, "example.test"),
        ] {
            let mut profile = json!({"repoPath": "/r"});
            profile[key] = json!(vec![value; limit]);
            assert!(profile_valid(&profile), "{key} at limit");
            profile[key] = json!(vec![value; limit + 1]);
            assert!(!profile_valid(&profile), "{key} above limit");
        }
        for patch in [
            json!({"repoPath": ""}),
            json!({"publicHosts": ["https://example.test"]}),
            json!({"publicHosts": ["example.test/path"]}),
            json!({"dockerProjects": ["../escape"]}),
            json!({"hostServices": "true"}),
            json!({"executionScope": "all"}),
        ] {
            let mut profile = json!({"repoPath": "/r"});
            profile
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert!(!profile_valid(&profile), "{profile}");
        }
        for confirmed in [Value::Null, json!(false), json!("true"), json!(1)] {
            let body = json!({"profile": {"repoPath": "/r"}, "confirmed": confirmed});
            assert!(profile_body(body.as_object().unwrap()).is_err());
        }
        let body = json!({"profile": {"repoPath": "/r"}, "confirmed": true});
        assert!(profile_body(body.as_object().unwrap()).is_ok());
    }

    #[test]
    fn create_and_resume_schemas_reject_wrong_types_and_unknown_fields() {
        let good = json!({"templateName": "Recipe", "description": "Goal", "approvalTimeoutMs": 0});
        assert!(create_body(good.as_object().unwrap()).is_ok());
        for patch in [
            json!({"templateName": ""}),
            json!({"description": ""}),
            json!({"sessionId": null}),
            json!({"approvalTimeoutMs": -1}),
            json!({"maxRetries": "1"}),
            json!({"params": []}),
            json!({"extra": true}),
        ] {
            let mut body = good.clone();
            body.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert!(create_body(body.as_object().unwrap()).is_err(), "{body}");
        }
        assert!(matches!(
            resume_body(&json!({})),
            Ok(ResumeBody { from_seq: None, .. })
        ));
        assert!(matches!(
            resume_body(&json!({"fromSeq": 0})),
            Ok(ResumeBody {
                from_seq: Some(0.0),
                ..
            })
        ));
        // Known issue #35: the coordinator targets.
        let targeted =
            resume_body(&json!({"itemId": "b", "fromStage": "n4", "resumeLanes": ["c"]}))
                .unwrap_or_else(|_| panic!("targets parse"));
        assert_eq!(
            (
                targeted.item.as_deref(),
                targeted.from_stage.as_deref(),
                targeted.lanes
            ),
            (Some("b"), Some("n4"), Some(vec!["c".to_owned()]))
        );
        for body in [
            Value::Null,
            json!([]),
            json!({"fromSeq": "1"}),
            json!({"fromSeq": null}),
            json!({"extra": 1}),
            json!({"fromSeq": 1, "fromStage": "n4"}),
            json!({"resumeLanes": "c"}),
        ] {
            assert!(resume_body(&body).is_err(), "{body}");
        }
    }
}
