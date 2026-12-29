//! The distil offer of an answer (src/api/routes/distill-nudge.ts over
//! src/core/learning/distill-nudge-service.ts) and interactive answers
//! (src/api/routes/inline-ui.ts).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use octipus_tools::ToolContext;
use octipus_tools::mcp_client::bridge;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;

use super::super::spaces::{Out, Refusal, done, iso};
use super::{
    body_object, find_scoped, has_chat_scope, may_act, not_found, parse_row, reply, user_of,
    uuid_param,
};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::turn_tools::{AgentRef, Turn, app_call};

/// `personalChatOf(m.session_id)`.
const PERSONAL_CHAT: &str = "EXISTS (SELECT 1 FROM sessions ps WHERE ps.id = m.session_id AND ps.kind <> 'room'
    AND (ps.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = ps.workspace_id AND pw.kind = 'personal')))";

fn no_store(r: Result<Reply, Failure>) -> Result<Response, Failure> {
    let mut res = r?.into_response();
    res.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `findLatestPersonalAnswer(sessionId)`: `(id, metadata)`.
async fn latest_answer(
    db: &sqlx::PgPool,
    session: &str,
) -> Result<Option<(String, Value)>, Failure> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT m.id::text, m.metadata::text FROM messages m WHERE m.session_id = $1::uuid AND m.role = 'assistant'
           AND {} AND coalesce(m.metadata->>'kind', '') <> 'progress' AND {PERSONAL_CHAT}
         ORDER BY m.created_at DESC, m.id DESC LIMIT 1",
        super::VISIBLE
    )))
    .bind(session)
    .fetch_optional(db)
    .await?;
    row.map(|(id, m)| {
        Ok((
            id,
            m.map(|m| parse_row(&m)).transpose()?.unwrap_or(Value::Null),
        ))
    })
    .transpose()
}

/// `GET /api/sessions/{id}/distill-nudge`.
pub(crate) async fn distill_nudge(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Response, Failure> {
    uuid_param(&id)?;
    no_store(done(
        async {
            let user = user_of(&p)?;
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?.ok_or_else(not_found)?;
            if user.actor_user_id.is_some() || !may_act(Some(&s), &user.id) {
                return Ok(Reply::ok(json!({ "nudge": null })));
            }
            let nudge = latest_answer(db, s.id()).await?.and_then(|(mid, meta)| {
                let n = meta.get("skillNudge")?;
                (n.get("state") == Some(&json!("offered"))
                    && n.get("userId") == Some(&json!(user.id)))
                .then(|| json!({ "messageId": mid, "offeredAt": n.get("offeredAt") }))
            });
            Ok(Reply::ok(json!({ "nudge": nudge })))
        }
        .await,
    ))
}

fn nudge_error(status: StatusCode, code: &str, message: &str) -> Refusal {
    reply(status, json!({ "error": message, "code": code }))
}

/// `POST /api/sessions/{id}/distill-nudge/{messageId}`: `resolveDistillNudge`.
// ponytail: `accept` runs the `distill_skill` tool, which is Node's until the
// cutover; here it answers `failed` and leaves the offer open (deviation,
// owner c9764a53).
pub(crate) async fn distill_decide(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, message)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    uuid_param(&message)?;
    let b = body_object(&bytes)?;
    let decision = match b.get("decision").and_then(Value::as_str) {
        Some(d @ ("accept" | "dismiss" | "never")) => d.to_owned(),
        _ => return Err(Failure::Validation("body".into())),
    };
    done(
        async {
            let user = user_of(&p)?;
            if !has_chat_scope(&p) {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Chat scope required" })));
            }
            if user.actor_user_id.is_some() {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Not available while acting as another user." })));
            }
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?;
            if !may_act(s.as_ref(), &user.id) {
                return Err(not_found());
            }
            let s = s.ok_or_else(not_found)?;
            let row: Option<Option<String>> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT (m.metadata->'skillNudge')::text FROM messages m
                 WHERE m.id = $1::uuid AND m.session_id = $2::uuid AND {PERSONAL_CHAT} LIMIT 1"
            )))
            .bind(&message)
            .bind(s.id())
            .fetch_optional(db)
            .await?;
            let nudge = row.flatten().map(|n| parse_row(&n)).transpose()?;
            let Some(nudge) = nudge.filter(|n| n.get("userId") == Some(&json!(user.id))) else {
                return Err(nudge_error(StatusCode::NOT_FOUND, "not_found", "No offer to distil this answer."));
            };
            let current = nudge.get("state").and_then(Value::as_str).unwrap_or_default();
            if current != "offered" {
                return Err(nudge_error(StatusCode::CONFLICT, "decided", &format!("This offer was already {current}.")));
            }
            if latest_answer(db, s.id()).await?.map(|a| a.0) != Some(message.clone()) {
                return Err(nudge_error(
                    StatusCode::CONFLICT,
                    "lapsed",
                    "This offer lapsed: another answer followed it. Ask the agent to distil the conversation into a skill instead.",
                ));
            }
            if decision == "accept" {
                return Err(nudge_error(
                    StatusCode::BAD_GATEWAY,
                    "failed",
                    "Distillation failed: distill_skill is not served by this process",
                ));
            }
            let mut next = nudge.clone();
            next["state"] = json!("dismissed");
            next["decidedAt"] = json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
            let moved = sqlx::query(
                "UPDATE messages SET metadata = jsonb_set(metadata, '{skillNudge}', $2::jsonb)
                 WHERE id = $1::uuid AND metadata->'skillNudge'->>'state' = 'offered'",
            )
            .bind(&message)
            .bind(next.to_string())
            .execute(db)
            .await?
            .rows_affected()
                > 0;
            if !moved {
                return Err(nudge_error(StatusCode::CONFLICT, "decided", "This offer was already decided."));
            }
            if decision == "never" {
                sqlx::query(
                    "UPDATE users SET preferences = jsonb_set(COALESCE(preferences, '{}'::jsonb), '{distillNudge}', 'false'::jsonb),
                       updated_at = now() WHERE id = $1::uuid",
                )
                .bind(&user.id)
                .execute(db)
                .await?;
                let logged = sqlx::query(
                    "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
                     VALUES ($1, 'settings_changed', 'user', $1, $2::jsonb)",
                )
                .bind(&user.id)
                .bind(json!({ "setting": "preferences.distillNudge", "enabled": false, "via": "distill-nudge" }).to_string())
                .execute(db)
                .await;
                if let Err(err) = logged {
                    tracing::error!(%err, user_id = %user.id, "Distil offer preference saved but audit write failed");
                }
                return Ok(Reply::ok(json!({
                    "state": "dismissed", "optedOut": true,
                    "message": "You will not be offered this again. Turn it back on under Settings → Profile.",
                })));
            }
            Ok(Reply::ok(json!({ "state": "dismissed", "message": "Not distilled." })))
        }
        .await,
    )
}

fn answer_not_found() -> Refusal {
    reply(
        StatusCode::NOT_FOUND,
        json!({ "error": "Interactive answer not found" }),
    )
}

/// `inlineUiRepository.getInSession(id, sessionId)`, as the GET shapes it.
pub(crate) async fn block_in(
    db: &sqlx::PgPool,
    block: &str,
    session: &str,
) -> Result<Option<Value>, Failure> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', id, 'sessionId', session_id, 'title', title, 'kind', kind,
           'view', view, 'state', state, 'heightHint', height_hint, 'css', css, 'html', html, 'js', js,
           'scripts', scripts, 'tainted', tainted, 'risk', risk, 'issues', issues, 'createdAt', {})::text
         FROM inline_ui_blocks WHERE id = $1::uuid AND session_id = $2::uuid LIMIT 1",
        iso("created_at")
    )))
    .bind(block.to_lowercase())
    .bind(session)
    .fetch_optional(db)
    .await?;
    row.map(|r| parse_row(&r)).transpose()
}

/// `GET /api/sessions/{id}/inline-ui/{blockId}`.
pub(crate) async fn inline_ui(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, block)): Path<(String, String)>,
) -> Result<Response, Failure> {
    no_store(done(
        async {
            let user = user_of(&p)?;
            if !is_uuid(&id) || !is_uuid(&block) {
                return Err(answer_not_found());
            }
            let db = state.db()?;
            // `inlineUiReader`: the scoped chat, else a room the caller may read.
            let shared = match find_scoped(db, &p, &id).await? {
                Some(s) => s.0.get("groupChannelId").is_some_and(|g| !g.is_null()),
                None => {
                    if super::super::rooms::room_workspace_for(&state, &user.id, &id)
                        .await?
                        .is_none()
                    {
                        return Err(answer_not_found());
                    }
                    true
                }
            };
            let mut b = block_in(db, &block, &id)
                .await?
                .ok_or_else(answer_not_found)?;
            let created = b["createdAt"].take();
            let obj = b
                .as_object_mut()
                .ok_or_else(|| Failure::internal("block row"))?;
            obj.remove("createdAt");
            obj.insert("shared".into(), json!(shared));
            obj.insert("createdAt".into(), created);
            Ok(Reply::ok(json!({ "block": b })))
        }
        .await,
    ))
}

/// `GET /api/sessions/{id}/apps/{appId}`: the page of an MCP App a tool call
/// of this conversation came with, read from its server now.
pub(crate) async fn mcp_app(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, app)): Path<(String, String)>,
) -> Result<Response, Failure> {
    no_store(done(
        async {
            let found = app_of(&state, &p, &id, &app).await?;
            let shared: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM workspaces WHERE id::text = $1 AND kind = 'shared')",
            )
            .bind(&found.workspace)
            .fetch_one(state.db()?)
            .await?;
            let (server, resource) = (found.text("serverId"), found.text("resourceUri"));
            let context = ToolContext {
                user_id: found.user.clone(),
                session_id: id.clone(),
                agent_id: found.text("agentId"),
                in_space: shared,
                workspace_id: found.workspace.clone(),
                ..ToolContext::default()
            };
            match bridge().app_page(&server, &resource, &context).await {
                Ok(html) => Ok(Reply::ok(json!({ "html": html }))),
                Err(err) => Ok(app_refused(err.message())),
            }
        }
        .await,
    ))
}

/// `POST /api/sessions/{id}/apps/{appId}/call`: what the page asks of its
/// server, `{method: "tools/call", params: {name, arguments}}` or
/// `{method: "resources/read", params: {uri}}`. It runs as a tool call of the
/// person who asks: allowed, refused or put to them like an agent's.
pub(crate) async fn mcp_app_call(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, app)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Response, Failure> {
    no_store(done(
        async {
            if !has_chat_scope(&p) {
                return Err(reply(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Calling a tool needs the chat scope" }),
                ));
            }
            let found = app_of(&state, &p, &id, &app).await?;
            let body = body_object(&bytes)?;
            let invalid = || Refusal::from(Failure::Validation("body".into()));
            let params = body.get("params").cloned().unwrap_or_default();
            let server = found.text("serverId");
            let text = |key: &str| {
                params[key]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(invalid)
            };
            let (name, args) = match body.get("method").and_then(Value::as_str) {
                Some("tools/call") => {
                    let arguments = match &params["arguments"] {
                        Value::Null => json!({}),
                        v if v.is_object() => v.clone(),
                        _ => return Err(invalid()),
                    };
                    let tool = text("name")?;
                    (
                        "mcp_app_call",
                        json!({"server_id": server, "tool_name": tool, "arguments": arguments}),
                    )
                }
                Some("resources/read") => (
                    "mcp_read_resource",
                    json!({"server_id": server, "uri": text("uri")?}),
                ),
                _ => return Err(invalid()),
            };
            let turn = Turn {
                agent: AgentRef::Fixed(found.text("agentId")),
                user_id: found.user,
                session_id: id.clone(),
                workspace_id: found.workspace,
                role: "general".into(),
                root: true,
                topic: None,
                model_name: None,
                funding: None,
                trigger: "user".into(),
                asked: crate::turn_tools::Asked::Nobody,
                companion_revision: None,
            };
            match app_call(&state, turn, name, args).await {
                Ok(result) => Ok(Reply::ok(json!({ "result": result }))),
                Err(message) => Ok(app_refused(&message)),
            }
        }
        .await,
    ))
}

/// An app call of a conversation the caller may read.
struct AppOf {
    user: String,
    workspace: Option<String>,
    call: Value,
}

impl AppOf {
    fn text(&self, key: &str) -> String {
        self.call[key].as_str().unwrap_or_default().to_owned()
    }
}

async fn app_of(state: &AppState, p: &Principal, id: &str, app: &str) -> Out<AppOf> {
    let user = user_of(p)?;
    if !is_uuid(id) || !is_uuid(app) {
        return Err(app_not_found());
    }
    let db = state.db()?;
    // The same readers as an interactive answer: the scoped chat, else a
    // room the caller may read.
    let workspace = match find_scoped(db, p, id).await? {
        Some(s) => s.workspace_id().map(str::to_owned),
        None => Some(
            super::super::rooms::room_workspace_for(state, &user.id, id)
                .await?
                .ok_or_else(app_not_found)?,
        ),
    };
    let stored: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT (m.metadata->'mcpApps')::text FROM messages m
          WHERE m.session_id = $1::uuid AND {}
            AND m.metadata->'mcpApps' @> jsonb_build_array(jsonb_build_object('id', $2::text))
          LIMIT 1",
        super::VISIBLE
    )))
    .bind(id)
    .bind(app)
    .fetch_optional(db)
    .await?;
    let apps: Value = stored
        .map(|s| parse_row(&s))
        .transpose()?
        .unwrap_or_default();
    let call = apps
        .as_array()
        .and_then(|a| a.iter().find(|a| a["id"] == app))
        .cloned()
        .ok_or_else(app_not_found)?;
    Ok(AppOf {
        user: user.id.clone(),
        workspace,
        call,
    })
}

fn app_refused(message: &str) -> Reply {
    Reply::status(StatusCode::CONFLICT, json!({ "error": message }))
}

fn app_not_found() -> Refusal {
    reply(StatusCode::NOT_FOUND, json!({ "error": "App not found" }))
}

/// `ARTIFACT_SLUG_RE`: `^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$`.
fn valid_slug(s: &str) -> bool {
    let b = s.as_bytes();
    let ok = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=64).contains(&b.len())
        && ok(&b[0])
        && ok(&b[b.len() - 1])
        && b.iter().all(|c| ok(c) || *c == b'-')
}

/// `POST /api/sessions/{id}/inline-ui/{blockId}/promote`.
// ponytail: the copy itself (`promotedPage`, an HTML sanitizer over
// htmlparser2) is not ported: every check runs here, the save answers 500
// (deviation, owner c9764a53).
pub(crate) async fn inline_ui_promote(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, block)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let (Some(Value::String(title)), Some(Value::String(slug))) = (b.get("title"), b.get("slug"))
    else {
        return Err(Failure::Validation("body".into()));
    };
    if b.get("visibility")
        .is_some_and(|v| v != "private" && v != "workspace")
    {
        return Err(Failure::Validation("body".into()));
    }
    done(
        async {
            let user = user_of(&p)?;
            if user.actor_user_id.is_some() {
                return Err(reply(StatusCode::FORBIDDEN, json!({ "error": "Saving as an artifact is off while acting as another user." })));
            }
            let native = state.native.as_ref().ok_or_else(|| Failure::internal("native route without a database"))?;
            if !super::super::tool_registry::enabled_modules(native).await.contains("artifacts") {
                return Err(reply(StatusCode::NOT_FOUND, json!({ "error": "Not found", "code": "module_off", "module": "artifacts" })));
            }
            if !is_uuid(&id) || !is_uuid(&block) {
                return Err(answer_not_found());
            }
            let db = state.db()?;
            let s = find_scoped(db, &p, &id).await?;
            if !may_act(s.as_ref(), &user.id) {
                return Err(answer_not_found());
            }
            let row = block_in(db, &block, &id).await?.ok_or_else(answer_not_found)?;
            if row["kind"] == "view" {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "This answer is a view of components, not a page: it cannot be saved as an artifact." })));
            }
            if row["tainted"] == true {
                return Err(reply(StatusCode::CONFLICT, json!({ "error": "This answer was made after reading content from outside, so it cannot be saved as an artifact." })));
            }
            let title = octipus_models::js::trim(title);
            if title.is_empty() || octipus_models::js::utf16_len(title) > 200 {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "A title of 1–200 characters is required." })));
            }
            if !valid_slug(slug) {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "invalid slug (lowercase, digits, dashes, 1-64 chars)" })));
            }
            if p.workspace.is_none() {
                return Err(reply(StatusCode::BAD_REQUEST, json!({ "error": "No workspace to save into." })));
            }
            let out: Out<Reply> = Err(Refusal::Fail(Failure::internal(
                "saving an interactive answer as an artifact is not served by this process",
            )));
            out
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::valid_slug;

    #[test]
    fn slugs_follow_artifact_rule() {
        assert!(valid_slug("a"));
        assert!(valid_slug("conf-block"));
        assert!(!valid_slug("-a"));
        assert!(!valid_slug("a-"));
        assert!(!valid_slug("A"));
        assert!(!valid_slug(&"a".repeat(65)));
    }
}
