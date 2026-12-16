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
pub(crate) mod cases;
pub(crate) mod chat;
pub(crate) mod companion;
pub(crate) mod contacts;
pub(crate) mod context_hooks;
pub(crate) mod devices;
pub(crate) mod evaluations;
pub(crate) mod gateway_routes;
pub(crate) mod graph;
pub(crate) mod knowledge;
pub(crate) mod memory;
pub(crate) mod notes;
pub(crate) mod notes_space;
pub(crate) mod notes_write;
pub(crate) mod notifications;
pub(crate) mod oauth_rest;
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
pub(crate) mod scim;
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
pub(crate) mod verification;
pub(crate) mod voice;
pub(crate) mod workspace;
pub(crate) mod workspaces;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{Method, Uri};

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
    let node = has_nul(&parts.uri, &bytes)
        || match group {
            Group::Notifications => false,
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
            Group::Vault => vault::to_node(
                &parts.method,
                &rest,
                parts.uri.query(),
                &parts.headers,
                &bytes,
            ),
            Group::Tools => {
                tools::to_node(native, &parts.method, &rest, &parts.headers, &bytes).await
            }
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
            Group::ContextHooks => {
                context_hooks::to_node(&parts.method, &rest, &parts.headers, &bytes)
            }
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

/// A NUL the request would hand to the database: `%00` in the path or query,
/// or a NUL in a buffered body (a raw byte or the JSON escape `\u0000`).
/// The database rejects NUL in text and jsonb, and the error body Node answers
/// with (often its SQL text) is Node's own, so Node answers these requests.
// ponytail: a literal `\\u0000` (escaped backslash) hands over too; harmless,
// Node answers it the same way.
fn has_nul(uri: &Uri, body: &[u8]) -> bool {
    let raw = uri.path_and_query().map_or("", |pq| pq.as_str());
    raw.contains("%00") || body.contains(&0) || body.windows(6).any(|w| w == b"\\u0000")
}

#[cfg(test)]
mod tests {
    use super::{hand_over, has_nul};
    use crate::pipeline::Native;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, Uri, header};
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

    #[test]
    fn nul_in_path_query_or_body() {
        let uri = |s: &str| s.parse::<Uri>().unwrap();
        assert!(has_nul(&uri("/api/notes/%00"), b""));
        assert!(has_nul(&uri("/api/notes?q=a%00b"), b""));
        assert!(has_nul(&uri("/api/tasks"), br#"{"title":"a\u0000"}"#));
        assert!(has_nul(&uri("/api/tasks"), b"{\"title\":\"a\0\"}"));
        assert!(!has_nul(&uri("/api/notes?q=%20"), br#"{"title":"\u0001"}"#));
    }

    #[test]
    fn nul_boundaries_and_literal_escapes() {
        let uri: Uri = "/api/tasks".parse().unwrap();
        for body in [
            b"\0".as_slice(),
            b"\0abc",
            b"abc\0",
            br"\u0000",
            br"abc\u0000",
            br"\\u0000",
        ] {
            assert!(has_nul(&uri, body), "{body:?}");
        }
        for body in [
            b"".as_slice(),
            b"u0000",
            br"\u000",
            br"\u0001",
            br"\u0010",
            b"%00",
        ] {
            assert!(!has_nul(&uri, body), "{body:?}");
        }
        for path in [
            "/api/tasks?%00=value",
            "/api/tasks?x=%00&x=ok",
            "/api/tasks?x=ok&x=%00",
            "/api/tasks?%00",
        ] {
            assert!(has_nul(&path.parse().unwrap(), b""), "{path}");
        }
        for path in [
            "/api/tasks?x=%2500",
            "/api/tasks?x=%0",
            "/api/tasks?x=%01",
            "/api/tasks?x=000",
        ] {
            assert!(!has_nul(&path.parse().unwrap(), b""), "{path}");
        }
    }

    #[tokio::test]
    async fn every_native_group_delegates_nul_queries_before_sql() {
        let native = native();
        for path in [
            "/api/notifications",
            "/api/settings",
            "/api/persona",
            "/api/notes",
            "/api/tasks",
            "/api/recurring-tasks",
            "/api/skills",
            "/api/knowledge",
            "/api/admin/audit",
            "/api/vault",
            "/api/tools",
        ] {
            for suffix in ["?value=a%00b", "?%00=value", "/%00"] {
                let uri = format!("{path}{suffix}");
                let req = Request::builder()
                    .uri(&uri)
                    .header("x-test-marker", "unchanged")
                    .body(Body::from("unread body"))
                    .unwrap();
                let req = hand_over(&native, req).await.expect_err(&uri);
                assert_eq!(req.uri().to_string(), uri);
                assert_eq!(req.headers()["x-test-marker"], "unchanged");
                assert_body(req, b"unread body").await;
            }
        }
        native.db.close().await;
    }

    #[tokio::test]
    async fn buffered_nul_bodies_reach_proxy_byte_for_byte() {
        let native = native();
        for (method, path) in [
            (Method::PUT, "/api/settings/logging.level"),
            (Method::PATCH, "/api/persona"),
            (Method::POST, "/api/notes"),
            (Method::POST, "/api/tasks"),
            (Method::PUT, "/api/tasks/id"),
            (Method::PATCH, "/api/tasks/id"),
            (Method::POST, "/api/recurring-tasks"),
            (Method::PATCH, "/api/skills/usage"),
            (Method::POST, "/api/knowledge/search"),
            (Method::POST, "/api/vault"),
        ] {
            for body in [
                br#"{"title":"a\u0000b"}"#.as_slice(),
                b"{\"title\":\"a\0b\"}",
                br#"{"\u0000":"key"}"#,
            ] {
                let req = Request::builder()
                    .method(method.clone())
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len())
                    .body(Body::from(body))
                    .unwrap();
                let req = hand_over(&native, req).await.expect_err(path);
                assert_eq!(req.method(), method);
                assert_eq!(
                    req.headers()[header::CONTENT_LENGTH],
                    body.len().to_string()
                );
                assert_body(req, body).await;
            }
        }
        native.db.close().await;
    }

    #[tokio::test]
    async fn clean_tasks_remain_native_with_body_intact() {
        let native = native();
        for method in [Method::POST, Method::PUT, Method::PATCH] {
            let body = br#"{"title":"normal \u0001 text"}"#;
            let req = Request::builder()
                .method(method)
                .uri("/api/tasks")
                .header(header::CONTENT_LENGTH, body.len())
                .body(Body::from(body.as_slice()))
                .unwrap();
            assert_body(hand_over(&native, req).await.unwrap(), body).await;
        }
        native.db.close().await;
    }

    #[tokio::test]
    async fn task_buffer_limit_and_unknown_lengths_preserve_proxy_body() {
        const LIMIT: usize = 1 << 20;
        let native = native();
        for length in [
            None,
            Some("invalid".to_owned()),
            Some((LIMIT + 1).to_string()),
        ] {
            let body = br#"{"title":"a\u0000b"}"#;
            let mut req = Request::builder().method(Method::POST).uri("/api/tasks");
            if let Some(length) = length {
                req = req.header(header::CONTENT_LENGTH, length);
            }
            assert_body(
                hand_over(&native, req.body(Body::from(body.as_slice())).unwrap())
                    .await
                    .unwrap_err(),
                body,
            )
            .await;
        }
        // Largest bufferable body, with the NUL escape ending at its last byte.
        let mut body = vec![b' '; LIMIT - 6];
        body.extend_from_slice(br"\u0000");
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/tasks")
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body.clone()))
            .unwrap();
        assert_body(hand_over(&native, req).await.unwrap_err(), &body).await;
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

    #[test]
    fn benchmark_nul_scan_without_timing_threshold() {
        let uri: Uri = "/api/tasks?status=open".parse().unwrap();
        let mut body = vec![b'x'; 1 << 20];
        body.extend_from_slice(br"\u0000");
        let started = std::time::Instant::now();
        for _ in 0..100 {
            assert!(has_nul(
                std::hint::black_box(&uri),
                std::hint::black_box(&body)
            ));
        }
        eprintln!(
            "100 NUL scans of 1 MiB: {:?} (observational)",
            started.elapsed()
        );
    }
}
