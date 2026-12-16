//! `tasks:read` / `tasks:write` of src/api/routes/plugin-host.ts over the
//! native `TaskRepo` ([`HostTasks`]): the user's tasks in the call's
//! workspace (a space's by the member's role), their provenance
//! (core/tasks/provenance.ts `taskProvenance`), and a create audited as a
//! task mutation by `plugin:<name>` (core/tasks/audit.ts).

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::authz::{Authorized, Host, Out, laundering_refusal, run};
use super::{is_uuid, note_host_read, raise_session_level};
use crate::pipeline::{Failure, Principal, User};
use crate::routes::spaces::status_of;
use crate::routes::tasks::tool::HostTasks;
use octipus_models::js;

pub(super) fn invalid() -> Response {
    axum::response::IntoResponse::into_response(Failure::Validation("request".into()))
}

/// The body when it is an object `check` accepts (Elysia's schema).
pub(super) fn body_of(
    bytes: &[u8],
    check: fn(&Map<String, Value>) -> bool,
) -> Option<Map<String, Value>> {
    match super::validate::body(bytes)? {
        Value::Object(o) if check(&o) => Some(o),
        _ => None,
    }
}

/// The query when `check` accepts it.
pub(super) fn query_of(
    raw: Option<&str>,
    check: fn(&Map<String, Value>) -> bool,
) -> Option<Map<String, Value>> {
    super::validate::query(raw).filter(check)
}

/// `ctx.set.status = status; return body`: a refusal whose code the audit row does not carry.
pub(super) fn answer(status: StatusCode, body: Value) -> Out {
    Out {
        status: Some(status),
        body,
        ..Out::default()
    }
}

/// What `run` answers a `SpaceError` with (`spaceErrorStatus`; its code in the audit row).
pub(super) fn space_refusal(code: &'static str, message: String) -> Out {
    Out::refuse(status_of(code), message, code)
}

/// `principalOf` as the pipeline's principal (a plain member, never an admin).
pub(super) fn principal(a: &Authorized) -> Principal {
    Principal {
        user: Some(User {
            id: a.principal.user_id.clone(),
            username: String::new(),
            is_admin: false,
            scopes: Vec::new(),
            credential: crate::pipeline::Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(a.principal.workspace.clone()),
    }
}

async fn repo(h: &Host, a: &Authorized) -> Result<HostTasks, Failure> {
    HostTasks::of(Arc::clone(&h.state), a.db.clone(), &principal(a)).await
}

/// A `HostOut` value, or the `SpaceError` answer.
macro_rules! or_space {
    ($e:expr) => {
        match $e? {
            Ok(v) => v,
            Err((code, message)) => return Ok(space_refusal(code, message)),
        }
    };
}

/// `taskProvenance(userId, [task])` for each task: the level and flow label
/// of its `sourceRef`, raised by the sessions it names that belong to the user.
async fn provenance(
    db: &PgPool,
    user: &str,
    tasks: &[Value],
) -> Result<Vec<(u8, Map<String, Value>)>, Failure> {
    const FLAGS: [&str; 3] = ["private", "secret", "suspicious"];
    let session_of = |t: &Value| {
        t.pointer("/sourceRef/sessionId")
            .and_then(Value::as_str)
            .filter(|s| is_uuid(s))
            .map(str::to_owned)
    };
    let mut ids: Vec<String> = tasks.iter().filter_map(session_of).collect();
    ids.sort();
    ids.dedup();
    let sessions: HashMap<String, (Option<i32>, Option<String>)> = if ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (String, Option<i32>, Option<String>)>(
            "SELECT id::text, protection_level::int, flow_label::text FROM sessions
              WHERE user_id = $1::uuid AND id = ANY($2::uuid[])",
        )
        .bind(user)
        .bind(&ids)
        .fetch_all(db)
        .await?
        .into_iter()
        .map(|(id, l, f)| (id, (l, f)))
        .collect()
    };
    Ok(tasks
        .iter()
        .map(|t| {
            let mut level = 1_u8;
            let mut label = Map::new();
            if let Some(r) = t.get("sourceRef").filter(|r| r.is_object()) {
                if let Some(l) = r
                    .get("protectionLevel")
                    .and_then(Value::as_f64)
                    .filter(|l| l.fract() == 0.0 && (1.0..=4.0).contains(l))
                {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let l = l as u8;
                    level = level.max(l);
                }
                for flag in FLAGS {
                    let v = r.get("flowLabel").and_then(|f| f.get(flag));
                    if v.is_some_and(js::truthy) {
                        let text = match v {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        label.insert(flag.into(), text.into());
                    }
                }
            }
            if let Some((stored, flow)) = session_of(t).and_then(|id| sessions.get(&id)) {
                // `Math.max(level, row.level ?? 1)`: the stored level as is.
                let stored = stored.unwrap_or(1);
                level = u8::try_from(stored.clamp(0, 255)).unwrap_or(1).max(level);
                if let Some(Value::Object(f)) =
                    flow.as_deref().and_then(|f| serde_json::from_str(f).ok())
                {
                    label.extend(f);
                }
            }
            (level, label)
        })
        .collect())
}

/// `GET /plugin-host/tasks`.
pub(crate) async fn tasks_list(h: Host, RawQuery(q): RawQuery) -> Response {
    let Some(q) = query_of(q.as_deref(), super::validate::tasks_query) else {
        return invalid();
    };
    let h2 = Host {
        state: Arc::clone(&h.state),
        headers: h.headers.clone(),
        ip: h.ip.clone(),
    };
    run(
        &h,
        "tasks.list",
        Some("tasks:read"),
        false,
        |a| async move {
            let status = q.get("status").and_then(Value::as_str);
            let all: Vec<Value> = or_space!(repo(&h2, &a).await?.list_own(status).await);
            let max = a.grant.max_protection;
            let levels = provenance(&a.db, &a.grant.user_id, &all).await?;
            let mut kept_levels = vec![];
            let mut tasks = vec![];
            for (task, (level, _)) in all.iter().zip(&levels) {
                if *level <= max {
                    kept_levels.push(*level);
                    tasks.push(json!({
                    "id": task.get("id"), "title": task.get("title"), "notes": task.get("notes"),
                    "status": task.get("status"), "priority": task.get("priority"),
                    "category": task.get("category"), "dueAt": task.get("dueAt"),
                    "createdAt": task.get("createdAt"),
                }));
                }
            }
            for level in &kept_levels {
                note_host_read(&a.db, &a.grant, *level).await?;
            }
            // `observeTaskProvenance`: the session's level, persisted.
            // ponytail: the in-memory flow label of a running session is the agent
            // runtime's (as in the tasks tool); the stored label is not touched.
            if let Some(top) = kept_levels.iter().max() {
                raise_session_level(&a.db, a.grant.session_id.as_deref(), *top).await;
            }
            Ok(Out::ok(json!({
                "withheld": all.len() - tasks.len(),
                "tasks": tasks,
            })))
        },
    )
    .await
}

/// `/^https?:\/\//i`.
fn http_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// `auditTaskMutation` of a plugin's create.
async fn audit_create(
    db: &PgPool,
    user: &str,
    task: &str,
    change: &[&str],
    plugin: &str,
    run: Option<&str>,
) {
    let run = run.filter(|s| is_uuid(s));
    let details = json!({
        "taskId": task, "op": "create", "change": change,
        "actor": { "kind": "system", "id": format!("plugin:{plugin}") }, "runId": run,
    });
    let written = sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
         VALUES ($1::uuid, 'task_mutated', 'task', $2, $3::uuid, $4::jsonb)",
    )
    .bind(user)
    .bind(task)
    .bind(run)
    .bind(details.to_string())
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::warn!(%err, task_id = task, op = "create", "Task audit write failed — mutation kept");
    }
}

/// `POST /plugin-host/tasks`.
pub(crate) async fn tasks_create(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, super::validate::tasks_create) else {
        return invalid();
    };
    let h2 = Host {
        state: Arc::clone(&h.state),
        headers: h.headers.clone(),
        ip: h.ip.clone(),
    };
    run(
        &h,
        "tasks.create",
        Some("tasks:write"),
        false,
        |a| async move {
            if let Some(refusal) = laundering_refusal(&a.grant, "tasks") {
                return Ok(refusal);
            }
            let text = |k: &str| b.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
            let due = match text("dueAt") {
                None => Value::Null,
                Some(raw) => match crate::routes::spaces::parse_js_date(raw) {
                    #[allow(clippy::cast_possible_truncation)]
                    Some(ms) => json!(super::iso(ms as i64)),
                    None => {
                        return Ok(answer(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "dueAt is not a date", "code": "invalid" }),
                        ));
                    }
                },
            };
            let link = b.get("link").and_then(Value::as_object);
            let url = link.and_then(|l| l.get("url")).and_then(Value::as_str);
            if url.is_some_and(|u| !http_url(u)) {
                return Ok(answer(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "link.url is an http(s) URL", "code": "invalid" }),
                ));
            }
            let category = text("category");
            let mut source_ref = Map::new();
            source_ref.insert("plugin".into(), a.grant.plugin.clone().into());
            source_ref.insert("tool".into(), a.grant.tool.clone().into());
            if let Some(url) = url {
                source_ref.insert("url".into(), url.into());
                if let Some(label) = link
                    .and_then(|l| l.get("label"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    source_ref.insert("label".into(), label.into());
                }
            }
            let mut data = Map::new();
            data.insert(
                "title".into(),
                b.get("title").cloned().unwrap_or(Value::Null),
            );
            data.insert(
                "notes".into(),
                b.get("notes").cloned().unwrap_or(Value::Null),
            );
            data.insert(
                "priority".into(),
                b.get("priority").cloned().unwrap_or(json!(0)),
            );
            data.insert("dueAt".into(), due);
            if let Some(c) = category {
                data.insert("category".into(), c.into());
            }
            data.insert("source".into(), "agent".into());
            data.insert("sourceRef".into(), Value::Object(source_ref));
            let task: Value = or_space!(repo(&h2, &a).await?.create(data).await);
            let id = task.get("id").and_then(Value::as_str).unwrap_or_default();
            let mut change = vec!["title", "notes", "priority", "dueAt"];
            if category.is_some() {
                change.push("category");
            }
            audit_create(
                &a.db,
                task.get("userId")
                    .and_then(Value::as_str)
                    .unwrap_or(&a.grant.user_id),
                id,
                &change,
                &a.grant.plugin,
                a.grant.session_id.as_deref(),
            )
            .await;
            Ok(Out::ok(json!({
                "id": task.get("id"), "title": task.get("title"), "status": task.get("status"),
            })))
        },
    )
    .await
}

#[cfg(test)]
mod unit {
    #[test]
    fn http_url_is_case_insensitive_and_needs_the_scheme() {
        assert!(super::http_url("HTTPS://x.de"));
        assert!(super::http_url("http://x"));
        assert!(!super::http_url("ftp://x"));
        assert!(!super::http_url("http:/x"));
        assert!(!super::http_url("htt"));
    }
}
