//! Native contract route groups (one module per `OpenAPI` tag).

pub(crate) mod audit;
pub(crate) mod knowledge;
pub(crate) mod notes;
pub(crate) mod notes_write;
pub(crate) mod notifications;
pub(crate) mod persona;
pub(crate) mod recurring_tasks;
pub(crate) mod settings;
pub(crate) mod settings_host;
pub(crate) mod skill_registry;
pub(crate) mod skills;
pub(crate) mod tasks;
pub(crate) mod tools;
pub(crate) mod vault;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;

use crate::pipeline::Native;

/// The route groups that keep some requests with Node.
#[derive(Clone, Copy)]
enum Group {
    Settings,
    Persona,
    Notes,
    Tasks,
    RecurringTasks,
    Skills,
    Knowledge,
    Audit,
    Vault,
    Tools,
}

/// Requests of a native route that stay with Node: `Err` hands the request
/// (body intact) to the proxy before the pipeline runs.
// One prefix and one decision per route group.
#[allow(clippy::too_many_lines)]
pub(crate) async fn hand_over(native: &Native, req: Request) -> Result<Request, Request> {
    let path = req.uri().path();
    let (group, rest) = if let Some(rest) = path.strip_prefix("/api/settings") {
        (Group::Settings, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/persona") {
        (Group::Persona, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/notes") {
        (Group::Notes, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/tasks") {
        (Group::Tasks, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/recurring-tasks") {
        (Group::RecurringTasks, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/skills") {
        (Group::Skills, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/knowledge") {
        (Group::Knowledge, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/admin/audit") {
        (Group::Audit, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/vault") {
        (Group::Vault, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/tools") {
        (Group::Tools, rest.to_owned())
    } else {
        return Ok(req);
    };
    let (parts, body) = req.into_parts();
    let reads_body = match group {
        Group::Settings => settings::reads_body(&parts.method, &rest),
        Group::Persona => persona::reads_body(&parts.method, &rest),
        Group::Notes => notes::reads_body(&parts.method, &rest),
        Group::Tasks | Group::Audit => false,
        Group::RecurringTasks => recurring_tasks::reads_body(&parts.method, &rest),
        Group::Skills => skills::reads_body(&parts.method, &rest),
        Group::Knowledge => knowledge::reads_body(&parts.method, &rest),
        Group::Vault => vault::reads_body(&parts.method, &rest),
        Group::Tools => tools::reads_body(&parts.method, &rest),
    };
    let (bytes, unread) = if reads_body {
        let Some(limit) = settings::bufferable(&parts.headers) else {
            return Err(Request::from_parts(parts, body));
        };
        match to_bytes(body, limit).await {
            Ok(b) => (b, None),
            // The client's body broke off; Node sees the same.
            Err(_) => return Err(Request::from_parts(parts, Body::empty())),
        }
    } else {
        (Bytes::new(), Some(body))
    };
    let node = match group {
        Group::Settings => {
            settings::to_node(native, &parts.method, &rest, &parts.headers, &bytes).await
        }
        Group::Persona => persona::to_node(&parts.method, &rest, &parts.headers, &bytes),
        Group::Notes => {
            notes::to_node(
                &native.db,
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            )
            .await
        }
        Group::Tasks => tasks::to_node(&parts.method, &rest, parts.uri.query()),
        Group::RecurringTasks => {
            recurring_tasks::to_node(
                &native.db,
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            )
            .await
        }
        Group::Skills => skills::to_node(
            &parts.method,
            &rest,
            parts.uri.query(),
            &parts.headers,
            &bytes,
        ),
        Group::Knowledge => {
            knowledge::to_node(
                &native.db,
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            )
            .await
        }
        Group::Audit => audit::to_node(&native.db, &rest, parts.uri.query()).await,
        Group::Vault => vault::to_node(
            &parts.method,
            &rest,
            parts.uri.query(),
            &parts.headers,
            &bytes,
        ),
        Group::Tools => tools::to_node(native, &parts.method, &rest, &parts.headers, &bytes).await,
    };
    let body = unread.unwrap_or_else(|| Body::from(bytes));
    let req = Request::from_parts(parts, body);
    if node { Err(req) } else { Ok(req) }
}
