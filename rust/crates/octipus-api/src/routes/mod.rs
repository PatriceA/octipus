//! Native contract route groups (one module per `OpenAPI` tag).

pub(crate) mod admin_lifecycle;
pub(crate) mod admin_orgs;
pub(crate) mod admin_rest;
pub(crate) mod admin_users;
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
pub(crate) mod evaluations;
pub(crate) mod gateway_routes;
pub(crate) mod graph;
pub(crate) mod health;
pub(crate) mod health_checker;
pub(crate) mod heartbeat;
pub(crate) mod knowledge;
pub(crate) mod local_engine;
pub(crate) mod logs;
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
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod settings_host;
pub(crate) mod skill_exchange;
pub(crate) mod skill_proposals;
pub(crate) mod skill_registry;
pub(crate) mod skills;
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
pub(crate) mod workspace;
pub(crate) mod workspaces;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::Method;

use crate::pipeline::Native;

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
    /// `/api/spaces/**` and `/api/invites/**`, mounted only dark (3j-3b-4).
    Spaces,
    /// `/api/pipelines/**`, mounted only dark (3j-3b-6b).
    Pipelines,
    /// `/api/artifacts/**`, mounted only dark (3j-3b-6).
    Artifacts,
}

/// Requests of a native route that stay with Node: `Err` hands the request
/// (body intact) to the proxy before the pipeline runs.
// One prefix and one decision per route group.
#[allow(clippy::too_many_lines)]
pub(crate) async fn hand_over(native: &Native, req: Request) -> Result<Request, Request> {
    let path = req.uri().path();
    // The hosted pages (dark, 3j-3b-6c): never a body.
    if path.starts_with("/a/") || path.starts_with("/__artifacts__/a/") {
        let path = path.to_owned();
        return if artifact_pages::to_node(&native.db, &path).await {
            Err(req)
        } else {
            Ok(req)
        };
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
    } else if ["/api/record-types", "/api/records"].iter().any(|p| {
        path.strip_prefix(p)
            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    }) {
        // The rest keeps its prefix: two prefixes share the group.
        (Group::Records, path["/api".len()..].to_owned())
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
        return Ok(req);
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
        | Group::Evaluations => false,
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
        Group::Records => records::reads_body(&parts.method, &rest),
        Group::Spaces => spaces::reads_body(&parts.method, &rest),
        Group::Pipelines => pipelines::reads_body(&parts.method, &rest),
        Group::Artifacts => artifacts::reads_body(&parts.method, &rest),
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
    let node = match group {
        // Native throughout (D14); Vault stays a group for its body.
        Group::Notifications | Group::Vault => false,
        Group::Settings => settings::to_node(&parts.method, &rest, &parts.headers, &bytes),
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
        Group::Tasks => {
            tasks::to_node(&native.db, &parts.method, &rest, parts.uri.query(), &bytes).await
        }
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
        Group::Skills => {
            skills::to_node(
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            ) || skill_exchange::to_node(native, &parts.method, &rest, &bytes).await
        }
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
        Group::Tools => tools::to_node(native, &parts.method, &rest, &parts.headers, &bytes).await,
        Group::Memory => memory::to_node(&rest, parts.uri.query()),
        Group::Verification => verification::to_node(&rest),
        Group::Graph => graph::to_node(parts.uri.query()),
        Group::Devices => devices::to_node(&parts.method, &rest, &parts.headers, &bytes),
        Group::Evaluations => evaluations::to_node(&parts.method, &rest, parts.uri.query()),
        Group::Records => records::to_node(
            &parts.method,
            &rest,
            parts.uri.query(),
            &parts.headers,
            &bytes,
        ),
        Group::Contacts => contacts::to_node(
            &parts.method,
            &rest,
            parts.uri.query(),
            &parts.headers,
            &bytes,
        ),
        Group::Cases => {
            cases::to_node(
                &native.db,
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            )
            .await
        }
        Group::ContextHooks => context_hooks::to_node(&parts.method, &rest, &parts.headers, &bytes),
        Group::Runs => runs::to_node(&rest, parts.uri.query()),
        Group::Trajectories => trajectories::to_node(&rest, parts.uri.query()),
        Group::Workspaces => workspaces::to_node(&parts.method, &rest, &parts.headers, &bytes),
        Group::Workspace => {
            workspace::to_node(&native.db, &parts.method, &rest, &parts.headers, &bytes).await
        }
        Group::Companion => {
            companion::to_node(&native.db, &parts.method, &rest, &parts.headers, &bytes).await
        }
        Group::Spaces => {
            spaces::to_node(native, &parts.method, &rest, &parts.headers, &bytes).await
        }
        Group::Pipelines => {
            pipelines::to_node(&native.db, &parts.method, &rest, &parts.headers, &bytes).await
        }
        Group::Artifacts => artifacts::to_node(native, &parts.method, &rest, &bytes).await,
    };
    // A space task write calls Node's notes as its caller while Node owns
    // the space's notes (`tasks::space`).
    if matches!(group, Group::Tasks) {
        let peer = parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|axum::extract::ConnectInfo(a)| a.ip());
        let caller = crate::proxy::Caller::of(&parts.headers, peer);
        parts.extensions.insert(caller);
    }
    let body = unread.unwrap_or_else(|| Body::from(bytes));
    let req = Request::from_parts(parts, body);
    if node { Err(req) } else { Ok(req) }
}

#[cfg(test)]
mod tests {
    use super::hand_over;
    use crate::pipeline::Native;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, header};
    use octipus_core::config::Env;
    use sqlx::postgres::PgPoolOptions;

    fn native() -> Native {
        // No connection is opened: these decisions must precede all SQL.
        Native::new(
            PgPoolOptions::new()
                .connect_lazy("postgresql://localhost:1/nul_guard_test")
                .unwrap(),
            Env::default(),
        )
    }

    async fn assert_body(req: Request, expected: &[u8]) {
        assert_eq!(
            to_bytes(req.into_body(), usize::MAX).await.unwrap(),
            expected
        );
    }

    /// D14: a NUL is the database's to refuse, as in Node; no hand-over.
    #[tokio::test]
    async fn nul_bodies_stay_native() {
        let native = native();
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
            assert!(hand_over(&native, req).await.is_ok());
        }
        native.db.close().await;
    }

    /// A body without a length (chunked) or with a wrong one is buffered here.
    #[tokio::test]
    async fn bodies_without_length_are_buffered_natively() {
        let native = native();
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
            let req = hand_over(&native, req.body(Body::from(body.as_slice())).unwrap())
                .await
                .unwrap();
            assert_eq!(req.headers()[header::CONTENT_TYPE], "application/json");
            assert_body(req, body).await;
        }
        native.db.close().await;
    }

    #[tokio::test]
    async fn urlencoded_bodies_reach_handlers_as_node_parses_them() {
        let native = native();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/tasks")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("title=a+b"))
            .unwrap();
        assert_body(
            hand_over(&native, req).await.unwrap(),
            br#"{"title":"a b"}"#,
        )
        .await;
        native.db.close().await;
    }

    #[tokio::test]
    async fn unrelated_routes_keep_their_body() {
        let native = native();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/unrelated?x=%00")
            .body(Body::from(b"\0".as_slice()))
            .unwrap();
        assert_body(hand_over(&native, req).await.unwrap(), b"\0").await;
        native.db.close().await;
    }
}
