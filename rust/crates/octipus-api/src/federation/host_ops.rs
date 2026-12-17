//! Host operations on authenticated links. A visitor handle is resolved
//! against the signed link's instance before any space operation.
use std::net::IpAddr;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use base64::Engine;
use octipus_tools::workspace_fs::WorkspaceFs;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::io::AsyncReadExt;
use unicode_normalization::UnicodeNormalization;

use super::host_virtual::Virtuals;
use super::link::LinkError;
use crate::AppState;
use crate::pipeline::{Credential, Failure, Principal, Reply, User, Workspace};
use crate::routes::{
    notes_space, rooms,
    spaces::{self, Refusal, Sp},
    tasks,
    tasks::tool::{HostOut, HostTasks},
};

fn internal(err: impl std::fmt::Display) -> LinkError {
    tracing::warn!(%err, "Federation host operation failed");
    LinkError::new("internal", "Internal error")
}

fn missing() -> LinkError {
    LinkError::new("not_found", "Not found")
}

fn refusal(err: Refusal) -> LinkError {
    match err {
        Refusal::Space("not_found", _) | Refusal::Reply(_) => missing(),
        Refusal::Space(code, message) => LinkError::new(code, message),
        Refusal::Fail(err) => internal(err),
    }
}

fn reply(result: Result<Reply, Failure>) -> Result<Value, LinkError> {
    let reply = result.map_err(internal)?;
    let value = reply.body().clone();
    if let Some(message) = value["error"].as_str() {
        let code = value["code"].as_str().unwrap_or("internal");
        return Err(if code == "not_found" {
            missing()
        } else {
            LinkError::new(code, message)
        });
    }
    Ok(value)
}

fn valid_text(value: &Value, min: usize, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| (min..=max).contains(&s.encode_utf16().count()))
}

fn bad_request() -> LinkError {
    LinkError::new("bad_request", "Invalid request body")
}

pub(super) async fn dispatch(
    state: &Arc<AppState>,
    instance: &str,
    key: &str,
    ip: IpAddr,
    request: &Value,
    virtuals: &mut Virtuals,
) -> Result<Value, LinkError> {
    let kind = request["type"]
        .as_str()
        .filter(|s| {
            if *s == "room.inline_ui" {
                return true;
            }
            let mut parts = s.split('.');
            (1..=64).contains(&s.len())
                && parts.all(|part| {
                    part.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
        })
        .ok_or_else(bad_request)?;
    let body = &request["body"];
    if kind == "ping" {
        return if body.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(json!({}))
        } else {
            Err(bad_request())
        };
    }
    if kind == "space.join" {
        return join(state, instance, key, ip, body).await;
    }
    let sp = Sp::new(state).await.map_err(refusal)?;
    if !sp.hosts() {
        return Err(missing());
    }
    let handle = request["as"]
        .as_str()
        .filter(|h| h.starts_with('~') && valid_text(&request["as"], 1, 200))
        .ok_or_else(missing)?;
    let member: Option<String> = sqlx::query_scalar(
        "SELECT u.id::text FROM users u JOIN federation_instances f ON f.instance_id = u.remote_instance_id
         WHERE u.kind = 'remote' AND u.is_active AND f.status = 'active' AND f.instance_id = $1 AND u.username = $2",
    ).bind(instance).bind(handle).fetch_optional(sp.db).await.map_err(internal)?;
    let user = member.ok_or_else(missing)?;
    if matches!(kind, "conn.close" | "gateway.frame") {
        return virtuals
            .dispatch(state, instance, &user, handle, request)
            .await;
    }
    member_operation(state, &sp, instance, handle, user, kind, body).await
}

async fn member_operation(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    instance: &str,
    handle: &str,
    user: String,
    kind: &str,
    body: &Value,
) -> Result<Value, LinkError> {
    let space = body["spaceId"]
        .as_str()
        .filter(|s| crate::pipeline::workspace::is_uuid(s))
        .ok_or_else(bad_request)?;
    if kind == "space.leave" {
        if body.as_object().is_none_or(|o| o.len() != 1) {
            return Err(bad_request());
        }
        let warnings = spaces::remove_remote_member(sp, None, instance, space, &user, handle)
            .await
            .map_err(refusal)?;
        return Ok(if warnings.is_empty() {
            json!({})
        } else {
            json!({"warning": warnings.join("; ")})
        });
    }
    let membership = spaces::membership_of(sp, &user, space)
        .await
        .map_err(refusal)?
        .ok_or_else(missing)?;
    if matches!(kind, "file.list" | "file.read") {
        let member = spaces::require_can(Some(membership), "read").map_err(refusal)?;
        return file_operation(
            sp,
            space,
            member.scope.map(|scope| scope.folders),
            kind,
            body,
        )
        .await;
    }
    let scope = membership.scope.as_ref().map(spaces::GuestScope::to_json);
    let archived = spaces::is_archived(&mut *sp.db.acquire().await.map_err(internal)?, space)
        .await
        .map_err(refusal)?;
    let principal = Principal {
        user: Some(User {
            id: user,
            username: handle.into(),
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(Workspace::Shared {
            id: space.into(),
            role: membership.role,
            archived,
        }),
    };
    if kind.starts_with("task.") {
        return task_operation(state, sp, principal, kind, body).await;
    }
    if matches!(
        kind,
        "space.info" | "space.members" | "space.rooms" | "note.list" | "memory.list"
    ) && body.as_object().is_none_or(|o| o.len() != 1)
    {
        return Err(bad_request());
    }
    if kind.starts_with("room.") {
        return room_operation(state, sp, space, principal, kind, body).await;
    }
    if kind.starts_with("note.") {
        return note_operation(state, sp, &principal, kind, body).await;
    }
    space_operation(state, space, principal, kind, scope).await
}

async fn space_operation(
    state: &Arc<AppState>,
    space: &str,
    principal: Principal,
    kind: &str,
    scope: Option<Value>,
) -> Result<Value, LinkError> {
    let path = || Path(space.to_owned());
    let state_ex = || State(Arc::clone(state));
    match kind {
        "memory.list" => {
            let result = reply(rooms::memory(state_ex(), Extension(principal), path()).await)?;
            let entries: Vec<Value> = result["entries"].as_array().into_iter().flatten().map(|e| {
                json!({"id":e["id"],"body":e["body"],"authorKind":e["authorKind"],"createdAt":e["createdAt"]})
            }).collect();
            Ok(json!({"entries": entries}))
        }
        "space.info" => {
            let space = reply(spaces::get_one(state_ex(), Extension(principal), path()).await)?;
            Ok(
                json!({"id":space["id"],"name":space["name"],"role":space["role"],"scope":scope,
                "memberCount":space["memberCount"],"archived":!space["archivedAt"].is_null(),
                "funding":space["funding"],"agentEditMode":space["agentEditMode"]}),
            )
        }
        "space.members" => {
            let result = reply(spaces::members(state_ex(), Extension(principal), path()).await)?;
            let members: Vec<Value> = result["members"].as_array().into_iter().flatten().map(|member| {
                json!({"userId":member["userId"],"displayName":member["displayName"].as_str().unwrap_or_default(),
                       "role":member["role"],"remote":member["remote"] == true,"instanceId":member["instanceId"]})
            }).collect();
            Ok(json!({"members":members}))
        }
        "space.rooms" => reply(rooms::list(state_ex(), Extension(principal), path()).await),
        _ => Err(LinkError::new(
            "unsupported",
            format!("unsupported request type {kind}"),
        )),
    }
}

async fn note_operation(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    principal: &Principal,
    kind: &str,
    body: &Value,
) -> Result<Value, LinkError> {
    match kind {
        "note.list" => notes_space::federation_list(sp, principal)
            .await
            .map_err(refusal),
        "note.read" => {
            if body.as_object().is_none_or(|o| o.len() != 2) {
                return Err(bad_request());
            }
            let note = body["noteId"]
                .as_str()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
                .ok_or_else(bad_request)?;
            notes_space::federation_read(state, sp, principal, note)
                .await
                .map_err(refusal)
        }
        "note.propose" => {
            if !body.as_object().is_some_and(|o| {
                o.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "spaceId" | "noteId" | "baseSha256" | "body" | "title"
                    )
                })
            }) {
                return Err(bad_request());
            }
            let note = body["noteId"]
                .as_str()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
                .ok_or_else(bad_request)?;
            let sha = body["baseSha256"]
                .as_str()
                .filter(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                .ok_or_else(bad_request)?;
            let content = body["body"]
                .as_str()
                .filter(|s| s.encode_utf16().count() <= 1_000_000)
                .ok_or_else(bad_request)?;
            let title = body
                .get("title")
                .map(|v| {
                    v.as_str()
                        .map(crate::pipeline::js_trim)
                        .filter(|s| (1..=500).contains(&s.encode_utf16().count()))
                        .ok_or_else(bad_request)
                })
                .transpose()?;
            notes_space::federation_propose(state, sp, principal, (note, sha, content, title))
                .await
                .map_err(refusal)
        }
        _ => Err(LinkError::new(
            "unsupported",
            format!("unsupported request type {kind}"),
        )),
    }
}

#[allow(clippy::too_many_lines)]
async fn room_operation(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    space: &str,
    principal: Principal,
    kind: &str,
    body: &Value,
) -> Result<Value, LinkError> {
    let state_ex = || State(Arc::clone(state));
    match kind {
        "room.inline_ui" => {
            if body.as_object().is_none_or(|o| o.len() != 3) {
                return Err(bad_request());
            }
            let uuid = |key| {
                body[key]
                    .as_str()
                    .filter(|id| crate::pipeline::workspace::is_uuid(id))
                    .ok_or_else(bad_request)
            };
            let room = uuid("roomId")?;
            let block = uuid("blockId")?;
            let accessible = rooms::room_workspace_for(
                state,
                principal.user.as_ref().map_or("", |u| &u.id),
                room,
            )
            .await
            .map_err(refusal)?;
            if accessible.as_deref() != Some(space) {
                return Err(missing());
            }
            let mut block = crate::routes::sessions::answers::block_in(sp.db, block, room)
                .await
                .map_err(internal)?
                .ok_or_else(missing)?;
            if let Some(fields) = block.as_object_mut() {
                fields.remove("sessionId");
            }
            Ok(json!({"block": block}))
        }
        "room.mute" => {
            if body.as_object().is_none_or(|o| o.len() != 3) {
                return Err(bad_request());
            }
            let room = body["roomId"]
                .as_str()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
                .ok_or_else(bad_request)?;
            let muted = body["muted"].as_bool().ok_or_else(bad_request)?;
            let input = axum::body::Bytes::from(json!({"muted": muted}).to_string());
            reply(
                rooms::me(
                    state_ex(),
                    Extension(principal),
                    Path((space.into(), room.into())),
                    input,
                )
                .await,
            )?;
            Ok(json!({"muted": muted}))
        }
        "room.page" => {
            if body.as_object().is_none_or(|o| {
                o.keys().any(|key| {
                    !["spaceId", "roomId", "limit", "before", "after"].contains(&key.as_str())
                })
            }) {
                return Err(bad_request());
            }
            let room = body["roomId"]
                .as_str()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
                .ok_or_else(bad_request)?;
            let mut query = Vec::new();
            for key in ["before", "after"] {
                if let Some(value) = body.get(key) {
                    let id = value
                        .as_str()
                        .filter(|id| crate::pipeline::workspace::is_uuid(id))
                        .ok_or_else(bad_request)?;
                    query.push((key, id.to_owned()));
                }
            }
            if let Some(value) = body.get("limit") {
                let limit = value
                    .as_u64()
                    .filter(|n| (1..=200).contains(n))
                    .ok_or_else(bad_request)?;
                query.push(("limit", limit.to_string()));
            }
            let raw = serde_urlencoded::to_string(query).map_err(internal)?;
            reply(
                rooms::messages(
                    state_ex(),
                    Extension(principal),
                    Path((space.into(), room.into())),
                    RawQuery(Some(raw)),
                )
                .await,
            )
        }
        _ => Err(LinkError::new(
            "unsupported",
            format!("unsupported request type {kind}"),
        )),
    }
}

const FILE_READ_MAX: usize = 1024 * 1024;

async fn file_operation(
    sp: &Sp<'_>,
    space: &str,
    folders: Option<Vec<String>>,
    kind: &str,
    body: &Value,
) -> Result<Value, LinkError> {
    if !body
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| matches!(k.as_str(), "spaceId" | "path")))
    {
        return Err(bad_request());
    }
    let raw = body
        .get("path")
        .map(|v| {
            v.as_str()
                .filter(|s| s.encode_utf16().count() <= 4096 && !s.contains('\0'))
                .ok_or_else(bad_request)
        })
        .transpose()?
        .unwrap_or_default();
    let config = crate::routes::tools::workspace_config(&sp.settings().service);
    let fs = WorkspaceFs::for_space(&config, space, folders.clone()).map_err(internal)?;
    if kind == "file.read" {
        if raw.is_empty() {
            return Err(bad_request());
        }
        let max = super::host_frame_limit(sp.settings());
        return read_file(&fs, raw, max).await;
    }
    let relative = raw.trim_matches('/');
    if relative.is_empty()
        && let Some(folders) = folders
    {
        let mut entries = Vec::new();
        for folder in folders {
            if let Ok(absolute) = fs.resolve(&folder)
                && tokio::fs::metadata(absolute)
                    .await
                    .is_ok_and(|info| info.is_dir())
            {
                entries.push(json!({"name":folder,"type":"dir","size":0}));
            }
        }
        return Ok(json!({"path":"","entries":entries}));
    }
    fs.ensure_root().map_err(internal)?;
    let absolute = fs
        .resolve(if relative.is_empty() { "." } else { relative })
        .map_err(|_| missing())?;
    let mut read = tokio::fs::read_dir(absolute).await.map_err(|_| missing())?;
    let mut entries = Vec::new();
    while let Some(entry) = read.next_entry().await.map_err(internal)? {
        let kind = entry.file_type().await.map_err(internal)?;
        let size = if kind.is_file() {
            entry.metadata().await.map_err(internal)?.len()
        } else if kind.is_dir() {
            0
        } else {
            continue;
        };
        entries.push((
            !kind.is_dir(),
            entry.file_name().to_string_lossy().into_owned(),
            size,
        ));
    }
    entries.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });
    let entries: Vec<Value> = entries.into_iter().map(|(file, name, size)| {
        json!({"name":name,"type":if file { "file" } else { "dir" },"size":size})
    }).collect();
    Ok(json!({"path":relative,"entries":entries}))
}

async fn read_file(fs: &WorkspaceFs, raw: &str, max_frame: usize) -> Result<Value, LinkError> {
    let path = fs
        .resolve(raw.trim_start_matches('/'))
        .map_err(|_| missing())?;
    if !tokio::fs::metadata(&path)
        .await
        .is_ok_and(|info| info.is_file())
    {
        return Err(missing());
    }
    let file = tokio::fs::File::open(path).await.map_err(|_| missing())?;
    if !file.metadata().await.is_ok_and(|info| info.is_file()) {
        return Err(missing());
    }
    let mut buffer = Vec::new();
    file.take((FILE_READ_MAX + 1) as u64)
        .read_to_end(&mut buffer)
        .await
        .map_err(internal)?;
    if buffer.len() > FILE_READ_MAX {
        return Err(LinkError::new(
            "too_large",
            format!("Files over {FILE_READ_MAX} bytes are not read over the link"),
        ));
    }
    let size = buffer.len();
    let (encoding, content) = match String::from_utf8(buffer) {
        Ok(text) => ("utf8", text),
        Err(bytes) => (
            "base64",
            base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes()),
        ),
    };
    let answer = json!({"path":raw,"size":size,"encoding":encoding,"content":content});
    let encoded = answer.to_string().len() + 512;
    if encoded > max_frame {
        return Err(LinkError::new(
            "too_large",
            format!(
                "This file ({size} bytes, {encoded} encoded) does not fit in one link frame of {max_frame} bytes (gateway.maxFrameBytes)"
            ),
        ));
    }
    Ok(answer)
}

fn task_result<T>(result: HostOut<T>) -> Result<T, LinkError> {
    result
        .map_err(internal)?
        .map_err(|(code, message)| LinkError::new(code, message))
}

#[allow(clippy::too_many_lines)]
async fn task_operation(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    principal: Principal,
    kind: &str,
    body: &Value,
) -> Result<Value, LinkError> {
    let keys: &[&str] = match kind {
        "task.list" => &["status"],
        "task.create" => &["title", "notes", "priority"],
        "task.read" | "task.checkout" | "task.release" => &["taskId"],
        "task.comment" => &["taskId", "body"],
        _ => {
            return Err(LinkError::new(
                "unsupported",
                format!("unsupported request type {kind}"),
            ));
        }
    };
    if !body.as_object().is_some_and(|obj| {
        obj.keys()
            .all(|k| k == "spaceId" || keys.contains(&k.as_str()))
    }) {
        return Err(bad_request());
    }
    let action = match kind {
        "task.list" | "task.read" => "read",
        "task.comment" => "comment",
        _ => "write",
    };
    let Some(Workspace::Shared { role, archived, .. }) = &principal.workspace else {
        return Err(missing());
    };
    if *archived && action != "read" {
        return Err(LinkError::new("archived", "This space is archived"));
    }
    if !spaces::can(Some(role), action) {
        return Err(LinkError::new(
            "forbidden_role",
            "This role cannot perform this action",
        ));
    }
    let tasks = HostTasks::of(Arc::clone(state), sp.db.clone(), &principal)
        .await
        .map_err(internal)?;
    if kind == "task.list" {
        let status = body
            .get("status")
            .map(|v| {
                v.as_str()
                    .filter(|s| matches!(*s, "open" | "in_progress" | "done" | "archived"))
                    .ok_or_else(bad_request)
            })
            .transpose()?;
        return Ok(json!({"tasks": task_result(tasks.list_own(status).await)?}));
    }
    if kind == "task.create" {
        let title = body["title"]
            .as_str()
            .map(crate::pipeline::js_trim)
            .filter(|s| (1..=500).contains(&s.encode_utf16().count()))
            .ok_or_else(bad_request)?;
        let notes = body
            .get("notes")
            .map(|v| {
                v.as_str()
                    .filter(|s| s.encode_utf16().count() <= 10_000)
                    .ok_or_else(bad_request)
            })
            .transpose()?;
        let priority = body
            .get("priority")
            .map(|v| v.as_u64().filter(|n| *n <= 3).ok_or_else(bad_request))
            .transpose()?
            .unwrap_or_default();
        let data = serde_json::Map::from_iter([
            ("title".into(), json!(title)),
            ("notes".into(), json!(notes)),
            ("priority".into(), json!(priority)),
            ("status".into(), json!("open")),
            ("source".into(), json!("user")),
        ]);
        return Ok(json!({"task": task_result(tasks.federation_create(data).await)?}));
    }
    let id = body["taskId"]
        .as_str()
        .filter(|id| crate::pipeline::workspace::is_uuid(id))
        .ok_or_else(bad_request)?;
    if kind == "task.read" {
        return task_result(tasks.federation_read(id).await)?.ok_or_else(missing);
    }
    let state_ex = State(Arc::clone(state));
    let caller = Extension(principal);
    let path = Path(id.to_owned());
    let bytes = |v: Value| axum::body::Bytes::from(v.to_string());
    let result = match kind {
        "task.checkout" => {
            tasks::checkout(state_ex, caller, path, bytes(json!({"early":false}))).await
        }
        "task.release" => tasks::release(state_ex, caller, path, bytes(json!({}))).await,
        "task.comment" => {
            if !valid_text(&body["body"], 1, 10_000) {
                return Err(bad_request());
            }
            return reply(
                tasks::comment(state_ex, caller, path, bytes(json!({"body":body["body"]}))).await,
            )
            .map(|comment| json!({"comment":comment}));
        }
        _ => return Err(bad_request()),
    };
    let value = result.map_err(internal)?;
    if let Some(message) = value.body()["error"].as_str() {
        let reason = value.body()["reason"].as_str().unwrap_or_default();
        if reason == "not_due" {
            return Err(LinkError::new(
                "conflict",
                format!(
                    "Task is not due until {}",
                    value.body()["dueAt"].as_str().unwrap_or_default()
                ),
            ));
        }
        if matches!(reason, "blocked" | "conflict")
            || message.starts_with("Task is checked out by ")
        {
            return Err(LinkError::new("conflict", message));
        }
    }
    Ok(json!({"task": reply(Ok(value))?}))
}

fn handle_base(name: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for ch in name.nfkd().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    slug.truncate(slug.len().min(32));
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "member".into()
    } else {
        slug.into()
    }
}

async fn remote_user(
    conn: &mut PgConnection,
    instance: &str,
    reference: &str,
    name: &str,
) -> Result<(String, String), LinkError> {
    let row = sqlx::query_as(
        "SELECT id::text, username FROM users WHERE kind = 'remote'
         AND remote_instance_id = $1 AND remote_user_ref = $2 FOR UPDATE",
    )
    .bind(instance)
    .bind(reference)
    .fetch_optional(&mut *conn)
    .await
    .map_err(internal)?;
    if let Some(row) = row {
        return Ok(row);
    }
    let base = handle_base(name);
    let short: String = instance.chars().take(8).collect();
    for suffix in 1..1000 {
        let username = if suffix == 1 {
            format!("~{base}@{short}")
        } else {
            format!("~{base}-{suffix}@{short}")
        };
        let row = sqlx::query_as(
            "INSERT INTO users (username, kind, remote_instance_id, remote_user_ref, install_models)
             VALUES ($1,'remote',$2,$3,false) ON CONFLICT DO NOTHING RETURNING id::text, username",
        ).bind(username).bind(instance).bind(reference).fetch_optional(&mut *conn).await.map_err(internal)?;
        if let Some(row) = row {
            return Ok(row);
        }
    }
    Err(LinkError::new(
        "internal",
        "No free handle for the remote member",
    ))
}

pub(super) async fn live_count(
    conn: &mut PgConnection,
    instance: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM workspace_members m JOIN users u ON u.id = m.user_id
         JOIN workspaces w ON w.id = m.workspace_id
         WHERE u.kind = 'remote' AND u.remote_instance_id = $1 AND w.kind = 'shared'",
    )
    .bind(instance)
    .fetch_one(conn)
    .await
}

#[allow(clippy::too_many_lines)]
async fn join(
    state: &AppState,
    instance: &str,
    key: &str,
    ip: IpAddr,
    body: &Value,
) -> Result<Value, LinkError> {
    let token = body["token"]
        .as_str()
        .filter(|s| spaces::token_ok(s))
        .ok_or_else(bad_request)?;
    let user = &body["user"];
    if body.as_object().is_none_or(|o| o.len() != 2)
        || user.as_object().is_none_or(|o| o.len() != 2)
    {
        return Err(bad_request());
    }
    let reference = user["ref"]
        .as_str()
        .filter(|_| valid_text(&user["ref"], 1, 200))
        .ok_or_else(bad_request)?;
    let name = user["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| (1..=40).contains(&n.encode_utf16().count()))
        .ok_or_else(bad_request)?;
    let sp = Sp::new(state).await.map_err(refusal)?;
    if !sp.hosts() {
        return Err(LinkError::new(
            "federation_off",
            "This install does not host spaces for other installs",
        ));
    }
    state
        .federation_host
        .admit_join(instance, ip)
        .map_err(|why| LinkError::new("rate_limited", why))?;
    let mut tx = sp.db.begin().await.map_err(internal)?;
    let (status, public): (String, String) = sqlx::query_as(
        "INSERT INTO federation_instances (instance_id, public_key) VALUES ($1,$2)
         ON CONFLICT (instance_id) DO UPDATE SET last_seen = now() RETURNING status, public_key",
    )
    .bind(instance)
    .bind(key)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    if status == "blocked" {
        return Err(LinkError::new("forbidden", "This install is blocked here"));
    }
    if public != key {
        return Err(LinkError::new("forbidden", "Instance key does not match"));
    }
    let (user, handle) = remote_user(&mut tx, instance, reference, name).await?;
    let accepted = spaces::accept_in_tx(&mut tx, &sp, &user, token)
        .await
        .map_err(|err| match err {
            Refusal::Space("not_found", _) => {
                LinkError::new("invite_invalid", "Invite not found or expired")
            }
            other => refusal(other),
        })?;
    if accepted.role == "owner" {
        return Err(LinkError::new(
            "forbidden_role",
            "An invite never makes an owner",
        ));
    }
    let max = sp
        .setting("federation.maxVisitorsPerInstance")
        .and_then(Value::as_i64)
        .unwrap_or(50);
    if !accepted.already_member && live_count(&mut tx, instance).await.map_err(internal)? > max {
        return Err(LinkError::new(
            "limit",
            format!("Members of your install already hold {max} memberships here"),
        ));
    }
    if !accepted.already_member {
        spaces::audit(
            &mut tx,
            &user,
            "space_joined_remote",
            &accepted.workspace_id,
            Some(("space_member", &user)),
            json!({"instanceId":instance,"memberHandle":handle,"role":accepted.role}),
        )
        .await
        .map_err(refusal)?;
    }
    let name: String = sqlx::query_scalar("SELECT name FROM workspaces WHERE id = $1::uuid")
        .bind(&accepted.workspace_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    state.federation_host.mark_joined(instance);
    spaces::after_accepted(&sp, &user, &accepted).await;
    let member = spaces::membership_of(&sp, &user, &accepted.workspace_id)
        .await
        .map_err(refusal)?
        .ok_or_else(missing)?;
    Ok(
        json!({"space":{"id":accepted.workspace_id,"name":name,"role":member.role,
                     "scope":member.scope.as_ref().map(spaces::GuestScope::to_json)},"member":{"handle":handle}}),
    )
}
