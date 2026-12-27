//! `/api/chat*`, dark (3j-3b-5d): src/api/routes/chat.ts over the
//! process's [`crate::agent_host::AgentHost`] (`getAgentService()`).
//!
//! Approvals: this process has no root-agent approval manager yet (nothing
//! here asks for one before the gateway cutover, c9764a53), so nothing is
//! pending; an answer to an already expired request gets its reason.

use crate::approvals::{Decision, NOT_FOUND, Responder};
use tracing::Instrument as _;

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use octipus_agent::root_turn::TurnOutcome;
use octipus_agent::service::commands::COMMANDS;
use octipus_agent::service::{CLEARED_RESPONSE, MessageOptions, MessageResult};
use octipus_agent::session_workspace::name_workspaces;
use octipus_models::registry::ModelRegistry;
use octipus_tools::cli_agent::worker::cli_tool_for;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::agents::host;
use super::sessions::{body_object, find_scoped, has_chat_scope, is_shared_workspace, may_act};
use crate::AppState;
use crate::gateway::handlers::commands::{ModelChoice, choose_model, no_text};
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::project_folder::{self, NotAssigned};

fn scope_missing() -> Reply {
    Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": "API token missing required scope \"api:chat\"" }),
    )
}

fn folder_refused(why: NotAssigned) -> Result<Reply, Failure> {
    let (status, code) = match why {
        NotAssigned::Busy(_) => (StatusCode::CONFLICT, "project_conflict"),
        NotAssigned::Refused(_) => (StatusCode::BAD_REQUEST, "project_unavailable"),
        NotAssigned::Failed(why) => return Err(Failure::internal(why)),
    };
    Ok(Reply::status(
        status,
        json!({ "error": why.message(), "code": code }),
    ))
}

fn model_unavailable(why: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": why, "code": "model_unavailable" }),
    )
}

/// `GET /api/chat/commands`.
pub(crate) async fn commands(Extension(p): Extension<Principal>) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    }
    if !has_chat_scope(&p) {
        return Ok(scope_missing());
    }
    let list: Vec<Value> = COMMANDS
        .iter()
        .map(|(name, description)| json!({ "name": name, "description": description }))
        .collect();
    Ok(Reply::ok(json!({ "commands": list })))
}

/// `t.Object` of `POST /api/chat`: the fields this port reads, each typed.
#[allow(clippy::struct_excessive_bools)] // one per flag of the request
struct ChatBody {
    message: String,
    session_id: Option<String>,
    channel: Option<String>,
    one_shot: bool,
    /// A program that looks after the turn's open questions itself.
    waits_for_approval: bool,
    output_mode: Option<&'static str>,
    spoken: bool,
    /// `fileRefs`, validated.
    file_refs: Vec<Value>,
    /// The model this turn's root agent runs on, instead of the session's.
    model: Option<String>,
    /// The project folder of the conversation; empty is not given.
    project_path: Option<String>,
    /// The client's own id for this turn, echoed on `chat.sent` and on the
    /// events that end it.
    turn_id: Option<String>,
    /// `mode` (S9): `None` queues as before; `steer` and `auto` try the
    /// running turn first, and the answer says what happened (`delivery`).
    mode: Option<Mode>,
    /// Tell the user's phones when the turn ended ([`crate::reply_push`]).
    notify: bool,
    want: Diagnostics,
}

/// How a REST message reaches a turn that is running (S9).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Waits for the running turn and runs as its own.
    Queue,
    /// Goes into the running turn, or is refused.
    Steer,
    /// Goes into the running turn, or else runs as its own.
    Auto,
}

impl ChatBody {
    /// A program sends this turn (an eval run, an MCP client), not a person
    /// at a client: nobody follows it.
    fn program(&self) -> bool {
        self.one_shot || self.channel.as_deref() == Some("mcp")
    }

    /// Nobody can answer what the turn asks.
    fn unattended(&self) -> bool {
        self.program() && !self.waits_for_approval
    }
}

/// What the caller asked to be told about its turn.
#[derive(Clone, Copy)]
struct Diagnostics {
    tools_used: bool,
    routed_roles: bool,
    usage: bool,
}

fn parse_body(b: &Map<String, Value>) -> Result<ChatBody, Failure> {
    let invalid = || Failure::Validation("body".into());
    let string = |k: &str| match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(invalid()),
    };
    let boolean = |k: &str| match b.get(k) {
        None => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        _ => Err(invalid()),
    };
    let message = string("message")?
        .filter(|m| !m.is_empty())
        .ok_or_else(invalid)?;
    let output_mode = match b.get("outputMode") {
        None => None,
        Some(v) if v == "inline" => Some("inline"),
        Some(v) if v == "file" => Some("file"),
        Some(_) => return Err(invalid()),
    };
    boolean("devMode")?;
    match b.get("renders") {
        None => {}
        Some(Value::Array(r))
            if r.len() <= 4
                && r.iter()
                    .all(|v| v.as_str().is_some_and(|s| s.encode_utf16().count() <= 32)) => {}
        Some(_) => return Err(invalid()),
    }
    let file_refs = match b.get("fileRefs") {
        None => Vec::new(),
        Some(Value::Array(r))
            if r.len() <= 10
                && r.iter().all(|f| {
                    f.get("path").is_some_and(Value::is_string)
                        && f.get("version").is_none_or(Value::is_string)
                        && f.get("protectionLevel").is_none_or(|v| {
                            v.as_f64()
                                .is_some_and(|n| (1.0..=4.0).contains(&n) && n.fract() == 0.0)
                        })
                }) =>
        {
            r.clone()
        }
        Some(_) => return Err(invalid()),
    };
    let mode = match b.get("mode") {
        None | Some(Value::Null) => None,
        Some(v) if v == "queue" => Some(Mode::Queue),
        Some(v) if v == "steer" => Some(Mode::Steer),
        Some(v) if v == "auto" => Some(Mode::Auto),
        Some(_) => return Err(invalid()),
    };
    let turn_id = string("turnId")?;
    if turn_id
        .as_ref()
        .is_some_and(|t| !(1..=64).contains(&t.chars().count()))
    {
        return Err(invalid());
    }
    Ok(ChatBody {
        message,
        session_id: string("sessionId")?,
        channel: string("channel")?,
        one_shot: boolean("oneShot")?,
        waits_for_approval: boolean("waitForApproval")?,
        output_mode,
        spoken: boolean("spoken")?,
        file_refs,
        model: string("model")?,
        project_path: string("projectPath")?.filter(|p| !p.is_empty()),
        turn_id,
        mode,
        notify: boolean("notify")?,
        want: Diagnostics {
            tools_used: boolean("toolsUsed")?,
            routed_roles: boolean("routedRoles")?,
            usage: boolean("usage")?,
        },
    })
}

/// `POST /api/chat` (idempotent `chat`).
pub(crate) async fn chat(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let b = body_object(&body)?;
    let parsed = parse_body(&b)?;
    let Some(user) = p.user.clone() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })).into_response());
    };
    let db = state.db()?.clone();
    // A client that retries under its key may well name the turn anew, or no
    // longer want to be told of its end.
    let mut asked = b;
    asked.remove("turnId");
    asked.remove("notify");
    let fingerprint = Value::Object(asked);
    let parsed = Arc::new(parsed);
    // In a task of its own: a client that hangs up drops this handler, and
    // the turn, its answer and the key's record must not end with it.
    let turn = tokio::spawn(
        async move {
            super::sessions::idempotent::run(&db, &headers, &user.id, "chat", &fingerprint, || {
                let (state, p, db, parsed) = (
                    Arc::clone(&state),
                    p.clone(),
                    db.clone(),
                    Arc::clone(&parsed),
                );
                // ponytail: the stored replay keeps the whole answer (Node cuts it at
                // 16 000 chars, `compactChatReply`); add a `stored` hook to
                // `idempotent::run` when replays of long answers matter.
                async move { chat_turn(&state, &p, &db, &parsed).await }
            })
            .await
        }
        // Under the request's `POST /api/chat` span.
        .in_current_span(),
    );
    turn.await
        .map_err(|err| Failure::internal(format!("The chat turn broke off: {err}")))?
}

#[allow(clippy::too_many_lines)] // the route in its order
async fn chat_turn(
    state: &Arc<AppState>,
    p: &Principal,
    db: &PgPool,
    body: &ChatBody,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    if !has_chat_scope(p) {
        return Ok(scope_missing());
    }
    let channel = body.channel.as_deref();
    if channel == Some("mobile-voice") && !module_on(state, "voice").await {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Not found", "code": "module_off", "module": "voice" }),
        ));
    }
    // Resolved before a session exists, and passed on by row name: a model
    // the caller cannot use leaves nothing behind.
    let model = match &body.model {
        None => None,
        Some(asked) => match requested_model(db, &user.id, asked).await? {
            Ok(name) => Some(name),
            Err(why) => return Ok(model_unavailable(&why)),
        },
    };
    // An admin also finds another user's chat by id: the turn is refused
    // there, and as on the socket nobody is told of it.
    let mut own = true;
    let session_id = match body.session_id.as_ref().filter(|id| !id.is_empty()) {
        Some(id) => {
            let Some(session) = find_scoped(db, p, id).await? else {
                return Ok(Reply::status(
                    StatusCode::NOT_FOUND,
                    json!({ "error": "Session not found" }),
                ));
            };
            own = may_act(Some(&session), &user.id);
            if let Some(path) = &body.project_path
                && !octipus_agent::service::is_session_control_message(&body.message)
                && let Err(why) =
                    Box::pin(project_folder::for_message(state, &user.id, id, path)).await
            {
                return folder_refused(why);
            }
            id.clone()
        }
        None => match new_session(state, db, p, &user.id, body).await? {
            Ok(id) => id,
            Err(refused) => return Ok(refused),
        },
    };
    // A bare number answers the session's open question (#52): channels
    // without buttons reply with the option's position.
    let numbered = state
        .approvals
        .pending(Some(&user.id))
        .into_iter()
        .find_map(|q| {
            q.numbered_answer(&session_id, &body.message)
                .map(|a| (q.id, a))
        });
    if let Some((request_id, answer)) = numbered {
        let decided = state
            .approvals
            .decide(
                state,
                &request_id,
                Responder::Owner(&user.id),
                true,
                Some(&answer),
            )
            .await?;
        if matches!(decided, Decision::Resolved(_)) {
            // No turn ended: the one that asked goes on, and its own end is
            // what the other clients wait for (`approval.resolved` told them).
            return Ok(Reply::ok(json!({
                "response": format!("Answered: {answer}"),
                "sessionId": session_id,
                "resolvedApproval": request_id,
            })));
        }
    }
    let service = &host(state)?.service;
    // S9: `steer` and `auto` try the running turn first.
    let mut delivery = body.mode.map(|_| ("ran", None::<String>));
    if matches!(body.mode, Some(Mode::Steer | Mode::Auto)) {
        let attempt = if !body.file_refs.is_empty() {
            octipus_agent::service::SteerAttempt::no(
                service.has_running_root(&session_id),
                "A message with files is never steered; it runs as its own turn.",
            )
        } else if own {
            service
                .steer_from(
                    &session_id,
                    &user.id,
                    &body.message,
                    body.channel.as_deref().unwrap_or("api"),
                )
                .await
        } else {
            octipus_agent::service::SteerAttempt::no(
                service.has_running_root(&session_id),
                "Only the conversation's owner steers it.",
            )
        };
        if attempt.steered {
            let mut out = json!({"sessionId": session_id, "delivery": "steered"});
            if let Some(id) = &attempt.message_id {
                out["messageId"] = json!(id);
            }
            if let Some(why) = &attempt.reason {
                out["reason"] = json!(why);
            }
            return Ok(Reply::ok(out));
        }
        let why = attempt
            .reason
            .unwrap_or_else(|| "No turn is running to steer.".into());
        if body.mode == Some(Mode::Steer) {
            return Ok(Reply::ok(json!({
                "sessionId": session_id,
                "delivery": "refused",
                "reason": why,
            })));
        }
        delivery = Some(if attempt.running {
            ("queued", Some(why))
        } else {
            ("ran", None)
        });
    } else if body.mode == Some(Mode::Queue) && service.has_running_root(&session_id) {
        delivery = Some(("queued", None));
    }
    let result = service
        .handle_message(
            &session_id,
            &user.id,
            &body.message,
            MessageOptions {
                channel: body.channel.clone(),
                forced_output_mode: body.output_mode,
                spoken: body.spoken,
                attached_files: body.file_refs.clone(),
                unattended: body.unattended(),
                turn_id: body.turn_id.clone(),
                workspace_id: p.workspace_id().map(str::to_owned),
                model,
                ..MessageOptions::default()
            },
        )
        .await;
    if own {
        service
            .publish_turn_end(
                &user.id,
                &session_id,
                body.turn_id.as_deref(),
                body.program(),
                &result,
            )
            .await;
        if body.notify && !body.program() {
            crate::reply_push::turn_ended(state, &user.id, &session_id, &result);
        }
    }
    // ponytail: a one-shot caller's hang-up does not stop its run (`chat`).
    match result {
        Ok(r) => {
            let mut out = r.to_json();
            if out.get("sessionId").is_none() {
                out["sessionId"] = json!(session_id);
            }
            let facts = turn_diagnostics(db, &r, body.want)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(%err, session_id, "Turn diagnostics lookup failed; the reply omits them");
                    Map::new()
                });
            // `spoken` is the bus marker, not part of the REST reply.
            if let Some(m) = out.as_object_mut() {
                m.extend(facts);
                m.remove("spoken");
                if r.control {
                    m.insert("control".into(), Value::Bool(true));
                }
                // Only what is not a plain success is told (`notStarted` too).
                if r.outcome == Some(TurnOutcome::Success) {
                    m.remove("outcome");
                }
                // Only when asked with a `mode`: the answer before S9 is kept.
                // A command answered at once did not wait for the turn.
                if r.control {
                    delivery = delivery.map(|_| ("ran", None));
                }
                if let Some((how, why)) = &delivery {
                    m.insert("delivery".into(), json!(how));
                    if let Some(why) = why {
                        m.insert("steerReason".into(), json!(why));
                    }
                }
            }
            // ponytail: no inline-UI fallback text and no speech-source
            // stripping; both come with the inline-ui item.
            Ok(Reply::ok(out))
        }
        Err(cancelled) => {
            tracing::info!(session_id, "Queued chat request dropped by stop");
            Ok(Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": cancelled.reason, "cancelled": true, "sessionId": session_id }),
            ))
        }
    }
}

/// The row name of the model a request asks for, by the rules of `/model`;
/// `Err` with the reason when the caller cannot use it or it cannot chat.
async fn requested_model(
    db: &PgPool,
    user: &str,
    asked: &str,
) -> Result<Result<String, String>, sqlx::Error> {
    let registry = ModelRegistry::new(db.clone());
    Ok(match choose_model(&registry, user, asked).await? {
        ModelChoice::Row(row) => Ok(row.name),
        ModelChoice::NoText(id) => Err(no_text(&id)),
        ModelChoice::Disabled(_) | ModelChoice::Unknown => {
            Err(format!("Model `{asked}` is not available"))
        }
    })
}

/// The asked-for `toolsUsed`, `routedRoles` and `usage` of a finished turn.
/// A turn that asks for none runs no query.
///
/// The turn is its root agent and every swarm descendant of it. Node bounded
/// it by the session's rows since a moment read before the message was
/// handled, which also took in whatever else ran in the session by then (the
/// turn it was queued behind, a REST agent); by agent, other work never
/// counts.
///
/// Limits:
/// - A child still running detached when the root answers counts with what it
///   has done so far.
/// - A pipeline the turn started is not a child: its agents are not counted.
/// - Model calls are the agents' completed loop calls (their `chat` rows in
///   `cost_log`); failed calls, the summary at the iteration limit and
///   compaction leave no such row. Calls a tool makes itself (vision,
///   embedding, image generation) are the tool's, and not counted.
/// - `toolErrors` are the calls that failed for the agent loop. A call its
///   tool answered is none, also when the answer reports a problem (a missing
///   parameter, a refused `spawn_child`, a command's exit code).
/// - A vendor CLI runs its own tools, which leave no rows: with one in the
///   turn, `toolsUsed` and `usage` are left out rather than answered with
///   zeros. So is `usage` when a provider reported no token counts.
///
/// A turn that did not succeed (an error, a limit, a stop) or was cleared
/// answers none of the fields: its calls failed or are not known, and a zero
/// would read as a measurement.
///
/// # Errors
/// A lookup failed: the caller answers without the fields, because a
/// diagnostic never costs the user the reply.
async fn turn_diagnostics(
    db: &PgPool,
    r: &MessageResult,
    want: Diagnostics,
) -> Result<Map<String, Value>, sqlx::Error> {
    let mut out = Map::new();
    if !(want.tools_used || want.routed_roles || want.usage) {
        return Ok(out);
    }
    let Some(session) = r.session_id.as_deref() else {
        return Ok(out);
    };
    if r.outcome.is_some_and(|o| o != TurnOutcome::Success) {
        return Ok(out);
    }
    // Without an agent: a command, which used nothing.
    // Only a cleared turn may have run one unnamed.
    if r.agent_id.is_none() && r.response == CLEARED_RESPONSE {
        return Ok(out);
    }
    let nodes: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "WITH RECURSIVE turn AS (
             SELECT $1::text AS id WHERE $1 IS NOT NULL
             UNION SELECT n.id FROM swarm_nodes n JOIN turn t ON n.parent_node_id = t.id)
         SELECT t.id, n.role, n.model FROM turn t LEFT JOIN swarm_nodes n ON n.id = t.id
          ORDER BY n.created_at",
    )
    .bind(&r.agent_id)
    .fetch_all(db)
    .await?;
    if want.routed_roles {
        let children = nodes.iter().filter(|n| Some(&n.0) != r.agent_id.as_ref());
        out.insert(
            "routedRoles".into(),
            json!(unique(children.filter_map(|n| n.1.as_deref()))),
        );
    }
    if !(want.tools_used || want.usage) {
        return Ok(out);
    }
    let ids: Vec<&str> = nodes.iter().map(|n| n.0.as_str()).collect();
    let calls: Vec<(String, i64, i64, i64, bool, bool)> = sqlx::query_as(
        "SELECT model_name, count(*), sum(input_tokens)::int8, sum(output_tokens)::int8,
                bool_or(metadata->>'provider' IS NOT DISTINCT FROM 'cli'),
                bool_or(metadata->>'usageAvailable' IS NOT DISTINCT FROM 'false')
           FROM cost_log
          WHERE session_id = $1::uuid AND agent_id = ANY($2) AND request_type = 'chat'
          GROUP BY model_name ORDER BY min(created_at)",
    )
    .bind(session)
    .bind(&ids)
    .fetch_all(db)
    .await?;
    // By model too: a CLI call that failed has no `cost_log` row.
    let cli = calls.iter().any(|c| c.4)
        || nodes
            .iter()
            .filter_map(|n| n.2.as_deref())
            .any(|model| cli_tool_for(model).is_some());
    if cli {
        return Ok(out);
    }
    let tools: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT coalesce(tool_name, ''), count(*),
                count(*) FILTER (WHERE metadata->>'isError' = 'true')
           FROM messages WHERE session_id = $1::uuid AND agent_id = ANY($2) AND role = 'tool'
          GROUP BY 1 ORDER BY min(created_at)",
    )
    .bind(session)
    .bind(&ids)
    .fetch_all(db)
    .await?;
    if want.tools_used {
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t.0.as_str())
            .filter(|n| !n.is_empty())
            .collect();
        out.insert("toolsUsed".into(), json!(names));
    }
    if want.usage && !calls.iter().any(|c| c.5) {
        let (input, output) = calls.iter().fold((0, 0), |(i, o), c| (i + c.2, o + c.3));
        out.insert(
            "usage".into(),
            json!({
                "inputTokens": input,
                "outputTokens": output,
                "totalTokens": input + output,
                "modelCalls": calls.iter().map(|c| c.1).sum::<i64>(),
                "toolCalls": tools.iter().map(|t| t.1).sum::<i64>(),
                "toolErrors": tools.iter().map(|t| t.2).sum::<i64>(),
                "models": calls.iter().map(|c| &c.0).collect::<Vec<_>>(),
            }),
        );
    }
    Ok(out)
}

/// `[...new Set(values)]`: first occurrences, in order.
fn unique<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out = Vec::new();
    for v in values {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

async fn module_on(state: &AppState, module: &str) -> bool {
    match state.native.as_ref() {
        Some(n) => n
            .settings()
            .current()
            .await
            .is_some_and(|s| s.modules_enabled.iter().any(|m| m == module)),
        None => false,
    }
}

/// The personal workspace a request runs in; `None` in a space.
fn personal(p: &Principal) -> Option<String> {
    match &p.workspace {
        Some(Workspace::Personal { id }) => Some(id.clone()),
        Some(Workspace::Shared { .. }) | None => None,
    }
}

/// The conversation of a message without one, in the folder it names.
async fn new_session(
    state: &AppState,
    db: &PgPool,
    p: &Principal,
    user: &str,
    body: &ChatBody,
) -> Result<Result<String, Reply>, Failure> {
    let context = match &body.project_path {
        None => json!({}),
        Some(path) => {
            let ws = personal(p);
            match Box::pin(project_folder::for_new(state, user, ws.as_deref(), path)).await {
                Ok(context) => context,
                Err(why) => return folder_refused(why).map(Err),
            }
        }
    };
    create_session(db, p, user, body, context).await.map(Ok)
}

/// `repos.sessions.create` of an auto-created chat session.
async fn create_session(
    db: &PgPool,
    p: &Principal,
    user: &str,
    body: &ChatBody,
    mut context: Value,
) -> Result<String, Failure> {
    let ws = personal(p);
    if is_shared_workspace(db, ws.as_deref()).await? {
        return Err(Failure::internal(
            "Personal content cannot be written into a shared workspace",
        ));
    }
    let suffix: String = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    if body.one_shot {
        context["oneShot"] = json!(true);
    }
    let title = octipus_agent::text::js_slice(&body.message, 0, 100);
    Ok(sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, context, metadata)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb, '{}'::jsonb) RETURNING id::text",
    )
    .bind(user)
    .bind(ws)
    .bind(body.channel.as_deref().filter(|c| !c.is_empty()).unwrap_or("webchat"))
    .bind(format!("chat-{suffix}"))
    .bind(title)
    .bind(context.to_string())
    .fetch_one(db)
    .await?)
}

/// `POST /api/chat/approve`.
pub(crate) async fn approve(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let valid = b.get("requestId").is_some_and(Value::is_string)
        && b.get("approved").is_some_and(Value::is_boolean)
        && b.get("response").is_none_or(Value::is_string);
    if !valid {
        return Err(Failure::Validation("body".into()));
    }
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    if !has_chat_scope(&p) {
        return Ok(scope_missing());
    }
    let request_id = b
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let answer = state
        .approvals
        .decide(
            &state,
            request_id,
            Responder::Owner(&user.id),
            b.get("approved") == Some(&Value::Bool(true)),
            b.get("response").and_then(Value::as_str),
        )
        .await?;
    Ok(Reply::ok(match answer {
        Decision::Resolved(_) => json!({"resolved":true}),
        Decision::Refused(reason) => json!({"error":reason}),
        Decision::Missing | Decision::Settled => json!({"error":NOT_FOUND}),
    }))
}

/// `GET /api/chat/approvals/pending`.
pub(crate) async fn pending(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    if !has_chat_scope(&p) {
        return Ok(scope_missing());
    }
    let mut approvals: Vec<_> = state
        .approvals
        .pending(Some(&user.id))
        .into_iter()
        .map(|p| {
            let mut v = p.public(crate::approvals::Audience::Rest);
            // Which conversation to open, also from another workspace.
            v["sessionId"] = json!(p.session);
            v
        })
        .collect();
    name_workspaces(state.db()?, &user.id, &mut approvals).await;
    Ok(Reply::ok(json!({"approvals":approvals})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_validation_follows_the_schema() {
        let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
        assert!(parse_body(&obj(json!({"message": ""}))).is_err());
        assert!(parse_body(&obj(json!({"message": "hi", "outputMode": "x"}))).is_err());
        let ok = parse_body(&obj(
            json!({"message": "hi", "channel": "mcp", "oneShot": true}),
        ));
        assert!(ok.is_ok_and(|b| b.one_shot && b.channel.as_deref() == Some("mcp")));
    }

    #[test]
    fn body_validation_rejects_null_and_wrong_optional_types() {
        for field in ["sessionId", "channel", "projectPath", "model", "turnId"] {
            for value in [Value::Null, json!(false), json!(1), json!([]), json!({})] {
                let mut body = json!({"message": "/help"});
                body[field] = value;
                assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
            }
        }
        for field in [
            "oneShot",
            "waitForApproval",
            "spoken",
            "routedRoles",
            "toolsUsed",
            "usage",
            "devMode",
        ] {
            for value in [Value::Null, json!(0), json!("false"), json!([])] {
                let mut body = json!({"message": "/help"});
                body[field] = value;
                assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
            }
        }
        for field in ["renders", "fileRefs"] {
            for value in [Value::Null, json!(""), json!({})] {
                let mut body = json!({"message": "/help"});
                body[field] = value;
                assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
            }
        }
    }

    /// The contract names what the route reads of a program's turn.
    #[test]
    fn the_contract_has_the_turn_options() {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../../contract/openapi.json")).unwrap();
        let body = &contract["paths"]["/api/chat"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"]["properties"];
        for field in ["oneShot", "waitForApproval", "spoken", "toolsUsed", "usage"] {
            assert_eq!(body[field]["type"], "boolean", "{field}");
        }
        assert_eq!(body["mode"]["enum"], json!(["queue", "steer", "auto"]));
    }

    #[test]
    fn a_mode_is_one_of_three_and_none_keeps_the_old_answer() {
        let mode = |v: Value| {
            let mut body = json!({"message": "hi"});
            body["mode"] = v;
            parse_body(body.as_object().unwrap()).map(|b| b.mode)
        };
        assert!(mode(json!("queue")).is_ok_and(|m| m == Some(Mode::Queue)));
        assert!(mode(json!("steer")).is_ok_and(|m| m == Some(Mode::Steer)));
        assert!(mode(json!("auto")).is_ok_and(|m| m == Some(Mode::Auto)));
        for bad in [json!("now"), json!(""), json!(1)] {
            assert!(mode(bad.clone()).is_err(), "{bad}");
        }
        assert!(mode(Value::Null).is_ok_and(|m| m.is_none()));
        let plain = parse_body(json!({"message": "hi"}).as_object().unwrap()).unwrap();
        assert!(plain.mode.is_none());
    }

    #[test]
    fn body_validation_preserves_turn_options_and_attachment_versions() {
        let body = json!({
            "message": " ", "sessionId": "", "channel": "mcp", "oneShot": true,
            "spoken": true, "outputMode": "file", "renders": [],
            "fileRefs": [{"path": "notes.txt", "version": "v1", "protectionLevel": 4}]
        });
        let parsed = parse_body(body.as_object().unwrap()).unwrap();
        assert_eq!(parsed.message, " ");
        assert_eq!(parsed.session_id.as_deref(), Some(""));
        assert_eq!(parsed.channel.as_deref(), Some("mcp"));
        assert!(parsed.one_shot);
        assert!(parsed.spoken);
        assert_eq!(parsed.output_mode, Some("file"));
        assert_eq!(
            parsed.file_refs,
            body["fileRefs"].as_array().unwrap().clone()
        );
    }

    #[test]
    fn body_validation_checks_nested_file_reference_fields() {
        for reference in [
            json!({"path":"file.txt", "version":null}),
            json!({"path":"file.txt", "version":3}),
            json!({"path":"file.txt", "protectionLevel":0}),
            json!({"path":"file.txt", "protectionLevel":5}),
            json!({"path":"file.txt", "protectionLevel":1.5}),
            json!({"path":"file.txt", "protectionLevel":"1"}),
            json!({"path":"file.txt", "protectionLevel":null}),
        ] {
            let body = json!({"message":"hi", "fileRefs":[reference]});
            assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
        }
        for level in 1..=4 {
            let body = json!({"message":"hi", "fileRefs":[{
                "path":"", "version":"", "protectionLevel":level
            }]});
            assert!(parse_body(body.as_object().unwrap()).is_ok(), "{body}");
        }
    }

    #[test]
    fn body_validation_rejects_malformed_reference_among_valid_files() {
        for invalid in [
            Value::Null,
            json!("file.txt"),
            json!([]),
            json!({}),
            json!({"path":null}),
            json!({"path":false}),
            json!({"path":1}),
            json!({"path":[]}),
            json!({"path":{}}),
        ] {
            for first in [true, false] {
                let valid = json!({"path":"ok.txt", "protectionLevel":4});
                let files = if first {
                    json!([invalid, valid])
                } else {
                    json!([valid, invalid])
                };
                let body = json!({"message":"hi", "fileRefs":files});
                assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
            }
        }
    }

    #[test]
    fn body_validation_checks_collection_and_utf16_boundaries() {
        for (renders, valid) in [
            (json!([]), true),
            (json!(vec!["x"; 4]), true),
            (json!(vec!["x"; 5]), false),
            (json!(["😀".repeat(16)]), true),
            (json!([format!("{}x", "😀".repeat(16))]), false),
            (json!([null]), false),
        ] {
            let body = json!({"message":"hi", "renders":renders});
            assert_eq!(
                parse_body(body.as_object().unwrap()).is_ok(),
                valid,
                "{body}"
            );
        }
        for (count, valid) in [(0, true), (10, true), (11, false)] {
            let body = json!({"message":"hi", "fileRefs":vec![json!({"path":"x"});count]});
            assert_eq!(
                parse_body(body.as_object().unwrap()).is_ok(),
                valid,
                "{body}"
            );
        }
        for field in [
            "oneShot",
            "waitForApproval",
            "spoken",
            "routedRoles",
            "toolsUsed",
            "usage",
            "devMode",
        ] {
            let mut body = json!({"message":"hi"});
            body[field] = json!("true");
            assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
        }
    }
}
