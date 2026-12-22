//! `/api/chat*`, dark (3j-3b-5d): src/api/routes/chat.ts over the
//! process's [`crate::agent_host::AgentHost`] (`getAgentService()`).
//!
//! Approvals: this process has no root-agent approval manager yet (nothing
//! here asks for one before the gateway cutover, c9764a53), so nothing is
//! pending; an answer to an already expired request gets its reason.

use crate::approvals::{Decision, NOT_FOUND, Responder};

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use octipus_agent::service::MessageOptions;
use octipus_agent::service::commands::COMMANDS;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::agents::host;
use super::sessions::{body_object, find_scoped, has_chat_scope, is_shared_workspace};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

fn scope_missing() -> Reply {
    Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": "API token missing required scope \"api:chat\"" }),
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
struct ChatBody {
    message: String,
    session_id: Option<String>,
    channel: Option<String>,
    one_shot: bool,
    output_mode: Option<&'static str>,
    spoken: bool,
    /// `fileRefs`, validated.
    file_refs: Vec<Value>,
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
    for k in ["routedRoles", "toolsUsed", "devMode"] {
        boolean(k)?;
    }
    string("projectPath")?;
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
    Ok(ChatBody {
        message,
        session_id: string("sessionId")?,
        channel: string("channel")?,
        one_shot: boolean("oneShot")?,
        output_mode,
        spoken: boolean("spoken")?,
        file_refs,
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
    let fingerprint = Value::Object(b);
    let parsed = Arc::new(parsed);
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
    // ponytail: devMode / projectPath are dropped (the non-admin rule); an
    // admin's dev session comes with the dev-mode tool group.
    let session_id = match body.session_id.as_ref().filter(|id| !id.is_empty()) {
        Some(id) => {
            if find_scoped(db, p, id).await?.is_none() {
                return Ok(Reply::status(
                    StatusCode::NOT_FOUND,
                    json!({ "error": "Session not found" }),
                ));
            }
            id.clone()
        }
        None => create_session(db, p, &user.id, body).await?,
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
            return Ok(Reply::ok(json!({
                "response": format!("Answered: {answer}"),
                "sessionId": session_id,
                "resolvedApproval": request_id,
            })));
        }
    }
    let service = &host(state)?.service;
    let result = service
        .handle_message(
            &session_id,
            &user.id,
            &body.message,
            MessageOptions {
                channel: body.channel.clone(),
                forced_output_mode: body.output_mode,
                spoken: body.spoken,
                reservation: None,
                attached_files: body.file_refs.clone(),
                group_context: None,
                read_only: false,
                internal: octipus_agent::service::InternalTurn::default(),
            },
        )
        .await;
    // ponytail: a one-shot caller's hang-up does not stop its run (axum drops
    // the handler future; the turn's own task finishes it).
    let _ = body.one_shot;
    match result {
        Ok(r) => {
            let mut out = r.to_json();
            if out.get("sessionId").is_none() {
                out["sessionId"] = json!(session_id);
            }
            // `spoken` is the bus marker, not part of the REST reply.
            if let Some(m) = out.as_object_mut() {
                m.remove("spoken");
                m.remove("outcome");
                m.remove("notStarted");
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

/// `repos.sessions.create` of an auto-created chat session.
async fn create_session(
    db: &PgPool,
    p: &Principal,
    user: &str,
    body: &ChatBody,
) -> Result<String, Failure> {
    let ws = match &p.workspace {
        Some(Workspace::Personal { id }) => Some(id.clone()),
        Some(Workspace::Shared { .. }) | None => None,
    };
    if is_shared_workspace(db, ws.as_deref()).await? {
        return Err(Failure::internal(
            "Personal content cannot be written into a shared workspace",
        ));
    }
    let suffix: String = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    let context = if body.one_shot {
        json!({ "oneShot": true })
    } else {
        json!({})
    };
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
        Decision::Expired(reason) => json!({"error":reason}),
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
    let approvals: Vec<_> = state
        .approvals
        .pending(Some(&user.id))
        .into_iter()
        .map(|p| p.public(crate::approvals::Audience::Rest))
        .collect();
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
        for field in ["sessionId", "channel", "projectPath"] {
            for value in [Value::Null, json!(false), json!(1), json!([]), json!({})] {
                let mut body = json!({"message": "/help"});
                body[field] = value;
                assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
            }
        }
        for field in ["oneShot", "spoken", "routedRoles", "toolsUsed", "devMode"] {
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
        for field in ["oneShot", "spoken", "routedRoles", "toolsUsed", "devMode"] {
            let mut body = json!({"message":"hi"});
            body[field] = json!("true");
            assert!(parse_body(body.as_object().unwrap()).is_err(), "{body}");
        }
    }
}
