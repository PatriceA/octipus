//! Native contract route groups (one module per `OpenAPI` tag).

pub(crate) mod admin_lifecycle;
pub(crate) mod admin_orgs;
pub(crate) mod admin_rest;
pub(crate) mod admin_users;
pub(crate) mod agent_packages;
pub(crate) mod agents;
pub(crate) mod agents_views;
pub(crate) mod artifact_client;
pub(crate) mod artifact_pages;
pub(crate) mod artifacts;
pub(crate) mod audit;
pub(crate) mod auth_login;
pub(crate) mod auth_rest;
pub(crate) mod backups;
pub(crate) mod calendar;
pub(crate) mod calendar_feed;
pub(crate) mod capabilities;
pub(crate) mod cases;
pub(crate) mod channels;
pub(crate) mod chat;
pub(crate) mod companion;
pub(crate) mod contacts;
pub(crate) mod context_hooks;
pub(crate) mod devices;
pub(crate) mod digest;
pub(crate) mod documents;
pub(crate) mod documents_worker;
pub(crate) mod email;
pub(crate) mod evaluations;
pub(crate) mod gateway_routes;
pub(crate) mod graph;
pub(crate) mod guest_links;
pub(crate) mod health;
pub(crate) mod health_checker;
pub(crate) mod heartbeat;
pub(crate) mod knowledge;
pub(crate) mod local_engine;
pub(crate) mod logs;
pub(crate) mod mail;
pub(crate) mod mcp;
pub(crate) mod media;
pub(crate) mod memory;
pub(crate) mod models;
pub(crate) mod modules;
pub(crate) mod node_body;
pub(crate) mod notes;
pub(crate) mod notes_space;
pub(crate) mod notes_write;
pub(crate) mod notifications;
pub(crate) mod oauth_rest;
pub(crate) mod onboarding;
pub(crate) mod openai_compat;
pub(crate) mod orgs;
pub(crate) mod passkey_rest;
pub(crate) mod permission_requests;
pub(crate) mod persona;
pub(crate) mod pipelines;
pub(crate) mod plugin_host;
pub(crate) mod plugin_market;
pub(crate) mod plugin_packages;
pub(crate) mod plugin_pages;
pub(crate) mod plugins;
pub(crate) mod protection;
pub(crate) mod records;
pub(crate) mod recurring_tasks;
pub(crate) mod roles;
pub(crate) mod rooms;
pub(crate) mod runs;
pub(crate) mod saml_rest;
pub(crate) mod scan_folders;
pub(crate) mod scim;
pub(crate) mod search;
pub(crate) mod session_settle;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod settings_host;
pub(crate) mod skill_exchange;
pub(crate) mod skill_proposals;
pub(crate) mod skill_registry;
pub(crate) mod skills;
pub(crate) mod space_changes;
pub(crate) mod space_connections;
pub(crate) mod spaces;
pub(crate) mod swarm;
pub(crate) mod tasks;
pub(crate) mod tool_registry;
pub(crate) mod tools;
pub(crate) mod topics;
pub(crate) mod trajectories;
pub(crate) mod vault;
pub(crate) mod vault_connection;
pub(crate) mod verification;
pub(crate) mod voice;
pub(crate) mod work_state;
pub(crate) mod workspace;
pub(crate) mod workspace_deletion;
pub(crate) mod workspace_overview;
pub(crate) mod workspaces;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::Method;

/// Decode captures using the registered route shape and Hono's tolerance for invalid UTF-8.
pub(crate) struct DecodedPath(pub Vec<String>);
pub(crate) struct DecodedParam(pub String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for DecodedPath {
    type Rejection = crate::pipeline::Failure;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let route = parts
            .extensions
            .get::<axum::extract::MatchedPath>()
            .ok_or_else(|| {
                crate::pipeline::Failure::internal("No registered route for path parameters")
            })?;
        let values = route
            .as_str()
            .split('/')
            .zip(parts.uri.path().split('/'))
            .filter(|(pattern, _)| pattern.starts_with('{') && pattern.ends_with('}'))
            .map(|(_, raw)| records::hono_decode(raw))
            .collect();
        Ok(Self(values))
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for DecodedParam {
    type Rejection = crate::pipeline::Failure;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let DecodedPath(params) = DecodedPath::from_request_parts(parts, state).await?;
        let [param] = params.try_into().map_err(|_| {
            crate::pipeline::Failure::internal("Expected one registered path parameter")
        })?;
        Ok(Self(param))
    }
}

/// The route groups that keep some requests with Node.
#[derive(Clone, Copy)]
enum Group {
    Notifications,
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
    Memory,
    Runs,
    Trajectories,
    Workspaces,
    Workspace,
    Companion,
    Verification,
    Devices,
    Graph,
    ContextHooks,
    Evaluations,
    Cases,
    Contacts,
    Records,
    RemoteSpaces,
    /// `/api/spaces/**` and `/api/invites/**`, mounted only dark (3j-3b-4).
    Spaces,
    /// `/api/pipelines/**`, mounted only dark (3j-3b-6b).
    Pipelines,
    /// `/api/artifacts/**`, mounted only dark (3j-3b-6).
    Artifacts,
}

/// Reads the body of the route groups that parse it before the pipeline runs,
/// canonicalised like Node's body parser; every request stays native (D14).
// One prefix per route group.
#[allow(clippy::too_many_lines)]
pub(crate) async fn read_group_body(req: Request) -> Request {
    let path = req.uri().path();
    // The hosted pages (dark, 3j-3b-6c): never a body.
    if path.starts_with("/a/") || path.starts_with("/__artifacts__/a/") {
        return req;
    }
    let (group, rest) = if let Some(rest) = path.strip_prefix("/api/notifications") {
        (Group::Notifications, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/settings") {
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
    } else if let Some(rest) = path.strip_prefix("/api/memory") {
        (Group::Memory, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/runs") {
        (Group::Runs, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/trajectories") {
        (Group::Trajectories, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/companion")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Companion, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/me/workspaces") {
        (Group::Workspaces, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/workspace")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Workspace, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/devices")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Devices, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/graph")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Graph, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/context-hooks")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::ContextHooks, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/evaluations")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Evaluations, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/cases")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Cases, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/contacts")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Contacts, rest.to_owned())
    } else if ["/api/record-types", "/api/records", "/api/forms"]
        .iter()
        .any(|p| {
            path.strip_prefix(p)
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        })
    {
        // The rest keeps its prefix because multiple prefixes share the group.
        (Group::Records, path["/api".len()..].to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/remote-spaces")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::RemoteSpaces, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/spaces")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Spaces, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/invites/") {
        // Never a body; no rest names a rooms route.
        (Group::Spaces, format!("/invites/{rest}"))
    } else if let Some(rest) = path
        .strip_prefix("/api/pipelines")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Pipelines, rest.to_owned())
    } else if let Some(rest) = path
        .strip_prefix("/api/artifacts")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        (Group::Artifacts, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/verification/") {
        (Group::Verification, format!("/{rest}"))
    } else {
        return req;
    };
    let (mut parts, body) = req.into_parts();
    let reads_body = match group {
        Group::Settings => settings::reads_body(&parts.method, &rest),
        Group::Persona => persona::reads_body(&parts.method, &rest),
        Group::Notes => notes::reads_body(&parts.method, &rest),
        Group::Notifications
        | Group::Audit
        | Group::Memory
        | Group::Runs
        | Group::Trajectories
        | Group::Verification
        | Group::Graph
        | Group::Evaluations
        | Group::Artifacts => false,
        // Only for the NUL check below; the tasks routes decide without it.
        Group::Tasks => matches!(parts.method, Method::POST | Method::PUT | Method::PATCH),
        Group::RecurringTasks => recurring_tasks::reads_body(&parts.method, &rest),
        Group::Skills => skills::reads_body(&parts.method, &rest),
        Group::Knowledge => knowledge::reads_body(&parts.method, &rest),
        Group::Vault => vault::reads_body(&parts.method, &rest),
        Group::Tools => tools::reads_body(&parts.method, &rest),
        Group::Workspaces => workspaces::reads_body(&parts.method, &rest),
        Group::Workspace => workspace::reads_body(&parts.method, &rest),
        Group::Companion => companion::reads_body(&parts.method, &rest),
        Group::Devices => devices::reads_body(&parts.method, &rest),
        Group::ContextHooks => context_hooks::reads_body(&parts.method, &rest),
        Group::Cases => cases::reads_body(&parts.method, &rest),
        Group::Contacts => contacts::reads_body(&parts.method, &rest),
        Group::Records if rest.starts_with("/forms/") => parts.method == Method::POST,
        Group::Records => records::reads_body(&parts.method, &rest),
        Group::RemoteSpaces => matches!(parts.method, Method::POST | Method::PATCH),
        Group::Spaces => spaces::reads_body(&parts.method, &rest),
        Group::Pipelines => pipelines::reads_body(&parts.method, &rest),
    };
    let (bytes, unread) = if reads_body {
        // Node reads any body up to its string limit, with or without a
        // length; one it cannot read (too long, broken off) is `undefined`.
        let raw = to_bytes(body, voice::NODE_BODY_LIMIT)
            .await
            .unwrap_or_default();
        (
            node_body::canonical(&parts.method, &mut parts.headers, raw),
            None,
        )
    } else {
        (Bytes::new(), Some(body))
    };
    let body = unread.unwrap_or_else(|| Body::from(bytes));
    Request::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::read_group_body;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, header};

    async fn assert_body(req: Request, expected: &[u8]) {
        assert_eq!(
            to_bytes(req.into_body(), usize::MAX).await.unwrap(),
            expected
        );
    }

    /// D14: a NUL is the database's to refuse, as in Node; no hand-over.
    #[tokio::test]
    async fn nul_bodies_stay_native() {
        for body in [
            br#"{"title":"a\u0000b"}"#.as_slice(),
            b"{\"title\":\"a\0b\"}",
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/tasks")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, body.len())
                .body(Body::from(body))
                .unwrap();
            read_group_body(req).await;
        }
    }

    /// A body without a length (chunked) or with a wrong one is buffered here.
    #[tokio::test]
    async fn bodies_without_length_are_buffered_natively() {
        for length in [
            None,
            Some("invalid".to_owned()),
            Some((2 << 20).to_string()),
        ] {
            let body = br#"{"title":"t"}"#;
            let mut req = Request::builder().method(Method::POST).uri("/api/tasks");
            if let Some(length) = length {
                req = req.header(header::CONTENT_LENGTH, length);
            }
            let req = read_group_body(req.body(Body::from(body.as_slice())).unwrap()).await;
            assert_eq!(req.headers()[header::CONTENT_TYPE], "application/json");
            assert_body(req, body).await;
        }
    }

    #[tokio::test]
    async fn urlencoded_bodies_reach_handlers_as_node_parses_them() {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/tasks")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("title=a+b"))
            .unwrap();
        assert_body(read_group_body(req).await, br#"{"title":"a b"}"#).await;
    }

    #[tokio::test]
    async fn unrelated_routes_keep_their_body() {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/unrelated?x=%00")
            .body(Body::from(b"\0".as_slice()))
            .unwrap();
        assert_body(read_group_body(req).await, b"\0").await;
    }
}
