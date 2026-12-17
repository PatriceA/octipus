//! Visitor requests for a remote space's notes, tasks, files, and rooms.
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State, rejection::PathRejection};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, patch, post};
use serde_json::{Value, json};

use super::{
    bad_answer, federation_off, host_error, host_rows, not_found, note, optional, own, text_len,
    unauthenticated, visiting, wire_uuid,
};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notes::body_object;
use crate::routes::notifications::query_map;
use crate::{AppState, NativeRoute};

fn bad_params() -> Failure {
    Failure::Validation("params".into())
}
fn bad_body() -> Failure {
    Failure::Validation("body".into())
}
fn bad_query() -> Failure {
    Failure::Validation("query".into())
}

fn hex(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn task(task: &Value) -> bool {
    wire_uuid(&task["id"])
        && text_len(&task["title"], 0, 500)
        && text_len(&task["status"], 0, 32)
        && optional(task, "notes", |notes| {
            notes.is_null() || text_len(notes, 0, 10_000)
        })
}

fn comment(comment: &Value) -> bool {
    wire_uuid(&comment["id"]) && text_len(&comment["body"], 0, 10_000)
}

fn file_entry(file: &Value) -> bool {
    text_len(&file["name"], 1, 1024)
        && file["name"]
            .as_str()
            .is_some_and(|n| !n.contains(['/', '\0']) && n != "." && n != "..")
        && matches!(file["type"].as_str(), Some("file" | "dir"))
        && file["size"].as_f64().is_some_and(|n| n >= 0.0)
}

fn room_message(msg: &Value) -> bool {
    wire_uuid(&msg["id"])
        && optional(msg, "roomId", wire_uuid)
        && text_len(&msg["role"], 0, 32)
        && text_len(&msg["content"], 0, 200_000)
        && text_len(&msg["createdAt"], 1, 64)
        && optional(msg, "metadata", Value::is_object)
        && ["authorUserId", "authorName", "agentId"]
            .into_iter()
            .all(|k| optional(msg, k, |v| v.is_null() || text_len(v, 0, 200)))
}

/// Match the peer response schema before returning its payload to the caller.
fn accepted(op: &str, data: &Value) -> bool {
    match op {
        "note.read" => {
            note(data) && text_len(&data["body"], 0, 2_000_000) && hex(&data["bodySha256"])
        }
        "note.propose" => {
            let p = &data["proposal"];
            wire_uuid(&p["id"])
                && wire_uuid(&p["noteId"])
                && text_len(&p["status"], 0, 32)
                && text_len(&p["updatedAt"], 1, 64)
        }
        "task.list" => host_rows(data, "tasks", 5_000, task),
        "task.read" => {
            task(&data["task"])
                && host_rows(data, "comments", 1_000, comment)
                && optional(data, "truncated", Value::is_boolean)
        }
        "task.create" | "task.checkout" | "task.release" => task(&data["task"]),
        "task.comment" => comment(&data["comment"]),
        "file.list" => {
            text_len(&data["path"], 0, 4096) && host_rows(data, "entries", 10_000, file_entry)
        }
        "file.read" => {
            text_len(&data["path"], 0, 4096)
                && text_len(&data["content"], 0, 3_000_000)
                && matches!(data["encoding"].as_str(), Some("utf8" | "base64"))
                && data["size"].as_f64().is_some_and(|n| n >= 0.0)
        }
        "room.page" => {
            data["hasMore"].is_boolean() && host_rows(data, "messages", 200, room_message)
        }
        "room.mute" => data["muted"].is_boolean(),
        "room.inline_ui" => legacy_inline_answer(&data["block"]),
        _ => false,
    }
}

fn legacy_inline_answer(block: &Value) -> bool {
    wire_uuid(&block["id"])
        && text_len(&block["title"], 0, 200)
        && optional(block, "kind", |v| v == "html")
        && block["heightHint"].as_u64().is_some_and(|n| n <= 100_000)
        && text_len(&block["css"], 0, 20_000)
        && text_len(&block["html"], 0, 60_000)
        && text_len(&block["js"], 0, 30_000)
        && block["scripts"].is_boolean()
        && block["tainted"].is_boolean()
        && matches!(block["risk"].as_str(), Some("normal" | "high"))
        && block["issues"]
            .as_array()
            .is_some_and(|issues| issues.len() <= 50 && issues.iter().all(|i| text_len(i, 0, 64)))
        && text_len(&block["createdAt"], 1, 64)
}

async fn forward(
    state: &Arc<AppState>,
    principal: Principal,
    id: &str,
    operation: &str,
    fields: Value,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user else {
        return Ok(unauthenticated());
    };
    let Some(row) = own(state, &user.id, id).await? else {
        return Ok(not_found());
    };
    if !visiting(state).await? {
        return Ok(federation_off());
    }
    let answer = state
        .federation_visitor()
        .forward_space(
            &row.host_instance_id,
            &row.host_url,
            &row.space_id,
            &row.member_handle,
            operation,
            fields,
        )
        .await;
    Ok(match answer {
        Ok(answer) if accepted(operation, &answer) => Reply::ok(answer),
        Ok(_) => bad_answer(operation),
        Err(err) => host_error(err),
    })
}

async fn note_read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, note_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    if !is_uuid(&note_id) {
        return Err(bad_params());
    }
    forward(&state, p, &id, "note.read", json!({"noteId":note_id})).await
}

async fn note_propose(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, note_id)): Path<(String, String)>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if !is_uuid(&note_id) {
        return Err(bad_params());
    }
    let body = Value::Object(body_object(&body)?);
    if !hex(&body["baseSha256"])
        || !text_len(&body["body"], 0, 1_000_000)
        || !optional(&body, "title", |v| text_len(v, 1, 500))
    {
        return Err(bad_body());
    }
    let mut fields = json!({"noteId":note_id,"baseSha256": body["baseSha256"],"body":body["body"]});
    if let Some(title) = body.get("title") {
        fields["title"] = title.clone();
    }
    forward(&state, p, &id, "note.propose", fields).await
}

async fn tasks(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let query = query_map(query.as_deref());
    let fields = match query.get("status").map(String::as_str) {
        Some(status @ ("open" | "in_progress" | "done" | "archived")) => json!({"status":status}),
        Some(_) => return Err(bad_query()),
        None => json!({}),
    };
    forward(&state, p, &id, "task.list", fields).await
}

async fn task_read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, task_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    if !is_uuid(&task_id) {
        return Err(bad_params());
    }
    forward(&state, p, &id, "task.read", json!({"taskId":task_id})).await
}

async fn task_create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let body = Value::Object(body_object(&body)?);
    if !text_len(&body["title"], 1, 500)
        || !optional(&body, "notes", |v| text_len(v, 0, 10_000))
        || !optional(&body, "priority", |v| {
            v.as_f64().is_some_and(|n| (0.0..=3.0).contains(&n))
        })
    {
        return Err(bad_body());
    }
    let mut fields = json!({"title":body["title"]});
    for key in ["notes", "priority"] {
        if let Some(value) = body.get(key) {
            fields[key] = value.clone();
        }
    }
    forward(&state, p, &id, "task.create", fields).await
}

async fn task_op(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, task_id, op)): Path<(String, String, String)>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if !is_uuid(&task_id) || !matches!(op.as_str(), "checkout" | "release" | "comment") {
        return Err(bad_params());
    }
    let body = if body.is_empty() {
        json!({})
    } else {
        Value::Object(body_object(&body)?)
    };
    if !optional(&body, "body", |v| text_len(v, 1, 10_000)) {
        return Err(bad_body());
    }
    if p.user.is_none() {
        return Ok(unauthenticated());
    }
    let mut fields = json!({"taskId":task_id});
    if op == "comment" {
        let Some(text) = body.get("body") else {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({"error":"A comment needs a body"}),
            ));
        };
        fields["body"] = text.clone();
    }
    forward(&state, p, &id, &format!("task.{op}"), fields).await
}

async fn files(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let query = query_map(query.as_deref());
    let fields = if let Some(path) = query.get("path").filter(|p| !p.is_empty()) {
        if path.encode_utf16().count() > 4096 {
            return Err(bad_query());
        }
        json!({"path":path})
    } else {
        json!({})
    };
    forward(&state, p, &id, "file.list", fields).await
}

async fn file_read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(unauthenticated());
    }
    let Ok(Path((id, path))) = path else {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({"error":"The file path is not validly encoded"}),
        ));
    };
    if path.is_empty() {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({"error":"A file path is required"}),
        ));
    }
    forward(&state, p, &id, "file.read", json!({"path":path})).await
}

async fn room_page(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    if !is_uuid(&room) {
        return Err(bad_params());
    }
    let query = query_map(query.as_deref());
    let mut fields = json!({"roomId":room});
    for key in ["before", "after"] {
        if let Some(value) = query.get(key) {
            if !is_uuid(value) {
                return Err(bad_query());
            }
            fields[key] = json!(value);
        }
    }
    if let Some(value) = query.get("limit") {
        let limit = value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| (1.0..=200.0).contains(n))
            .ok_or_else(bad_query)?;
        fields["limit"] = octipus_models::js::number(limit);
    }
    forward(&state, p, &id, "room.page", fields).await
}

async fn room_mute(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room)): Path<(String, String)>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if !is_uuid(&room) {
        return Err(bad_params());
    }
    let mut body = body_object(&body)?;
    let value = body
        .remove("muted")
        .filter(Value::is_boolean)
        .ok_or_else(bad_body)?;
    if !body.is_empty() {
        return Err(bad_body());
    }
    forward(
        &state,
        p,
        &id,
        "room.mute",
        json!({"roomId":room,"muted":value}),
    )
    .await
}

async fn inline_ui(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room, block)): Path<(String, String, String)>,
) -> Result<Response, Failure> {
    if !is_uuid(&room) || !is_uuid(&block) {
        return Err(bad_params());
    }
    let mut res = forward(
        &state,
        p,
        &id,
        "room.inline_ui",
        json!({"roomId":room,"blockId":block}),
    )
    .await?
    .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

async fn room_post(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    if !is_uuid(&room) {
        return Err(bad_params());
    }
    let body = body_object(&bytes)?;
    let mut frame = json!({"type":"room.post","roomId":room,"content":body["content"]});
    for key in ["addressed", "clientId", "inlineUi"] {
        if let Some(value) = body.get(key) {
            frame[key] = value.clone();
        }
    }
    let frame = crate::gateway::protocol::parse_client_message(&frame.to_string())
        .map_err(|_| bad_body())?;
    let Some(user) = p.user else {
        return Ok(unauthenticated());
    };
    let Some(row) = own(&state, &user.id, &id).await? else {
        return Ok(not_found());
    };
    if let Some(error) = crate::gateway::handlers::frame_scope_error(&user.scopes, &frame) {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({"error":error,"code":"missing_scope"}),
        ));
    }
    if frame.get("inlineUi").is_some() && user.actor_user_id.is_some() {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({"error":"Interactive answers do not answer while acting as another user."}),
        ));
    }
    if !visiting(&state).await? {
        return Ok(federation_off());
    }
    let answer = state
        .federation_visitor()
        .post_room(
            &row.host_instance_id,
            &row.host_url,
            &row.member_handle,
            frame,
        )
        .await;
    Ok(answer.map_or_else(host_error, Reply::ok))
}

pub(super) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("spaces"),
    };
    vec![
        (
            route("GET", "/api/remote-spaces/{id}/notes/{noteId}"),
            get(note_read),
        ),
        (
            route("POST", "/api/remote-spaces/{id}/notes/{noteId}/proposals"),
            post(note_propose),
        ),
        (route("GET", "/api/remote-spaces/{id}/tasks"), get(tasks)),
        (
            route("POST", "/api/remote-spaces/{id}/tasks"),
            post(task_create),
        ),
        (
            route("GET", "/api/remote-spaces/{id}/tasks/{taskId}"),
            get(task_read),
        ),
        (
            route("POST", "/api/remote-spaces/{id}/tasks/{taskId}/{op}"),
            post(task_op),
        ),
        (route("GET", "/api/remote-spaces/{id}/files"), get(files)),
        (
            route("GET", "/api/remote-spaces/{id}/files/{*}"),
            get(file_read),
        ),
        (
            route("GET", "/api/remote-spaces/{id}/rooms/{roomId}/messages"),
            get(room_page),
        ),
        (
            route("POST", "/api/remote-spaces/{id}/rooms/{roomId}/messages"),
            post(room_post),
        ),
        (
            route(
                "GET",
                "/api/remote-spaces/{id}/rooms/{roomId}/inline-ui/{blockId}",
            ),
            get(inline_ui),
        ),
        (
            route("PATCH", "/api/remote-spaces/{id}/rooms/{roomId}/me"),
            patch(room_mute),
        ),
    ]
}
