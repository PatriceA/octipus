//! Workspace resolution: the second derive of `createServer`
//! (src/api/server.ts), `resolveWorkspace` (src/security/workspace-resolver.ts)
//! and the space route rules of src/api/space-routes.ts.

use axum::http::{HeaderMap, Method};
use sqlx::PgPool;

use super::auth::Workspace;
use crate::pipeline::client_ip::header;

/// What the derive decided.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Resolved {
    /// Act in this workspace (`None`: the principal keeps no workspace).
    Use(Option<Workspace>),
    /// A workspace that is not there for the caller, or a space they are not
    /// a member of: 404 on `/api` and `/v1`.
    Denied,
}

/// One resolution step (`WorkspaceResolution`).
enum Step {
    Use(Workspace),
    Denied,
}

/// `SPACE_ROUTES`.
const SPACE_ROUTES: &[&str] = &[
    "/api/notes",
    "/api/tasks",
    "/api/cases",
    "/api/contacts",
    "/api/record-types",
    "/api/records",
    "/api/mail",
    "/api/protection",
    "/api/scan-folders",
    "/api/documents",
    "/api/artifacts",
    "/a",
    "/__artifacts__",
    "/api/knowledge",
    "/api/sessions",
    "/api/spaces",
    "/api/notifications",
];

fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(crate) fn is_space_route(path: &str) -> bool {
    SPACE_ROUTES.iter().any(|p| under(path, p))
}

/// `isDeniedWorkspaceExempt`.
pub(crate) fn is_denied_exempt(method: &Method, path: &str) -> bool {
    under(path, "/api/auth")
        || under(path, "/api/health")
        || path == "/api/me/workspaces"
        // They name the workspace themselves, also once it is deleted.
        || path.strip_prefix("/api/me/workspaces/").is_some_and(|rest| {
            rest.ends_with("/deletion")
                || rest.ends_with("/deletion/stop")
                || (method == Method::DELETE && !rest.contains('/'))
        })
        || (method == Method::GET
            && (path == "/api/spaces"
                // The rest of what a picker lists.
                || path == "/api/me/orgs"
                || path == "/api/remote-spaces"
                // Answers about every workspace, whichever is selected.
                || path == "/api/me/workspaces/overview"
                || path == "/api/me/needs-you"
                || under(path, "/api/me/sessions")))
}

pub(crate) fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Session(String),
    Agent(String),
    Pipeline(String),
}

/// `spaceTargetOf`. `Err` mirrors `decodeURIComponent` throwing on a
/// malformed agent id (Node: workspace unresolved).
pub(crate) fn space_target(
    method: &Method,
    path: &str,
    query: Option<&str>,
) -> Result<Option<Target>, ()> {
    let keeps = method == Method::GET
        || method == Method::HEAD
        || (method == Method::POST
            && (segments_match(path, "/api/agents/", "/stop")
                || pipeline_action(path).is_some_and(|a| a == "stop" || a == "pause")))
        || (method == Method::DELETE && single_segment(path, "/api/agents/").is_some());
    if !keeps {
        return Ok(None);
    }
    if let Some(rest) = path.strip_prefix("/api/agents/") {
        let id = rest.split('/').next().unwrap_or_default();
        if !id.is_empty() && id != "route" && id != "activity" {
            let decoded = percent_decode(id).ok_or(())?;
            return Ok(Some(Target::Agent(decoded)));
        }
    }
    if let Some(rest) = path.strip_prefix("/api/pipelines/") {
        let id = rest.split('/').next().unwrap_or_default();
        if is_uuid(id) {
            return Ok(Some(Target::Pipeline(id.to_owned())));
        }
    }
    if matches!(
        path,
        "/api/agents" | "/api/agents/activity" | "/api/pipelines"
    ) {
        let session =
            serde_urlencoded::from_str::<Vec<(String, String)>>(query.unwrap_or_default())
                .unwrap_or_default()
                .into_iter()
                .find_map(|(k, v)| (k == "sessionId").then_some(v));
        if let Some(id) = session.filter(|id| is_uuid(id)) {
            return Ok(Some(Target::Session(id)));
        }
    }
    Ok(None)
}

/// `/^\/api\/agents\/[^/]+\/stop$/`-style: one non-empty segment between.
fn segments_match(path: &str, prefix: &str, suffix: &str) -> bool {
    path.strip_prefix(prefix)
        .and_then(|r| r.strip_suffix(suffix))
        .is_some_and(|mid| !mid.is_empty() && !mid.contains('/'))
}

fn single_segment<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)
        .filter(|r| !r.is_empty() && !r.contains('/'))
}

fn pipeline_action(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/api/pipelines/")?;
    let (id, action) = rest.split_once('/')?;
    (!id.is_empty() && !action.contains('/')).then_some(action)
}

/// `decodeURIComponent`; `None` where it throws.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The derive for an authenticated user.
pub(crate) async fn resolve(
    db: &PgPool,
    user_id: &str,
    headers: &HeaderMap,
    method: &Method,
    path: &str,
    query: Option<&str>,
) -> Result<Resolved, sqlx::Error> {
    let raw = header(headers, "x-octipus-workspace");
    let step = match resolve_header(db, user_id, raw.as_deref()).await? {
        Step::Denied if !is_denied_exempt(method, path) => return Ok(Resolved::Denied),
        Step::Denied => default_workspace(db, user_id).await?,
        Step::Use(ws @ Workspace::Shared { .. }) => {
            route_workspace(db, user_id, ws, method, path, query).await?
        }
        other @ Step::Use(_) => other,
    };
    Ok(match step {
        Step::Use(ws) => Resolved::Use(Some(ws)),
        Step::Denied => Resolved::Denied,
    })
}

/// The workspace `id` names for `user_id`, as `resolveWorkspace` reads a
/// header: owned, a space they belong to, or their default when `id` names
/// none. `None`: there is no such workspace for them.
pub(crate) async fn workspace_named(
    db: &PgPool,
    user_id: &str,
    id: Option<&str>,
) -> Result<Option<Workspace>, sqlx::Error> {
    Ok(match resolve_header(db, user_id, id).await? {
        Step::Use(ws) => Some(ws),
        Step::Denied => {
            tracing::warn!(
                user_id,
                "A user is no longer in the workspace their content points at"
            );
            None
        }
    })
}

/// `resolveWorkspace`.
async fn resolve_header(
    db: &PgPool,
    user_id: &str,
    raw: Option<&str>,
) -> Result<Step, sqlx::Error> {
    let trimmed = raw.map(crate::pipeline::js_trim).unwrap_or_default();
    if trimmed.is_empty() || trimmed == "all" || trimmed == "default" {
        return default_workspace(db, user_id).await;
    }
    let by_uuid = is_uuid(trimmed);
    let owned: Option<String> = sqlx::query_scalar(if by_uuid {
        "SELECT id::text FROM workspaces WHERE id = $2::uuid AND user_id = $1::uuid AND kind = 'personal' LIMIT 1"
    } else {
        "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND slug = $2 AND kind = 'personal' LIMIT 1"
    })
    .bind(user_id)
    .bind(trimmed)
    .fetch_optional(db)
    .await?;
    if let Some(id) = owned {
        return Ok(Step::Use(Workspace::Personal { id }));
    }
    let space: Option<(String, bool)> = sqlx::query_as(if by_uuid {
        "SELECT id::text, archived_at IS NOT NULL FROM workspaces WHERE kind = 'shared' AND id = $1::uuid LIMIT 1"
    } else {
        "SELECT id::text, archived_at IS NOT NULL FROM workspaces WHERE kind = 'shared' AND slug = $1 LIMIT 1"
    })
    .bind(trimmed)
    .fetch_optional(db)
    .await?;
    // Never the default instead: what is written for a workspace that is gone
    // (deleted, handed to someone else, renamed) must not land in another.
    let Some((space_id, archived)) = space else {
        return Ok(Step::Denied);
    };
    // `getMembership`: the caller is a signed-in local, active user, so
    // `mayAct` reduces to the active local account.
    let role: Option<String> = sqlx::query_scalar(
        "SELECT m.role FROM workspace_members m
         JOIN workspaces w ON w.id = m.workspace_id
         JOIN users u ON u.id = m.user_id
         WHERE m.workspace_id = $1::uuid AND m.user_id = $2::uuid AND w.kind = 'shared'
           AND u.is_active = true AND u.kind = 'local'
         LIMIT 1",
    )
    .bind(&space_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    Ok(match role {
        Some(role) => Step::Use(Workspace::Shared {
            id: space_id,
            role,
            archived,
        }),
        None => Step::Denied,
    })
}

/// `defaultWorkspaceResolution` → `ensureDefaultWorkspace`: the user's
/// default workspace, promoting their `default`-slug workspace or creating
/// one (files under `default` unless another of theirs holds it) when none
/// is marked. The partial unique index on `(user_id) WHERE is_default` makes a
/// concurrent request's insert lose; the re-read then finds the winner.
/// Promotion is guarded by the current owner: a `default`-slug row that
/// changed owner between the read and the update is never promoted, and the
/// resolution starts over.
async fn default_workspace(db: &PgPool, user_id: &str) -> Result<Step, sqlx::Error> {
    // ponytail: 3 attempts; each lost race needs a concurrent ownership or
    // slug change, so more would only mask a writer stuck in a loop.
    for _ in 0..3 {
        if let Some(id) = try_default_workspace(db, user_id).await? {
            return Ok(Step::Use(Workspace::Personal { id }));
        }
    }
    Err(sqlx::Error::RowNotFound)
}

/// One resolution attempt; `None` when a concurrent change left no default.
async fn try_default_workspace(db: &PgPool, user_id: &str) -> Result<Option<String>, sqlx::Error> {
    if let Some(id) = find_default(db, user_id).await? {
        return Ok(Some(id));
    }
    let by_slug: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND slug = 'default' AND kind = 'personal' LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    let made: Option<String> = match by_slug {
        Some(id) => {
            sqlx::query_scalar(
                "UPDATE workspaces SET is_default = true, updated_at = now()
                 WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal' AND NOT EXISTS
                   (SELECT 1 FROM workspaces d WHERE d.user_id = $2::uuid AND d.is_default)
                 RETURNING id::text",
            )
            .bind(id)
            .bind(user_id)
            .fetch_optional(db)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "WITH n AS (SELECT gen_random_uuid() AS id)
                 INSERT INTO workspaces (id, user_id, slug, name, is_default, files_dir)
                 SELECT n.id, $1::uuid, 'default', 'Default', true,
                        CASE WHEN EXISTS (SELECT 1 FROM workspaces
                                          WHERE user_id = $1::uuid AND files_dir = 'default')
                             THEN n.id::text ELSE 'default' END
                 FROM n
                 ON CONFLICT DO NOTHING
                 RETURNING id::text",
            )
            .bind(user_id)
            .fetch_optional(db)
            .await?
        }
    };
    match made {
        Some(id) => Ok(Some(id)),
        None => find_default(db, user_id).await,
    }
}

/// Default personal workspace for a verified channel identity without HTTP context.
pub(crate) async fn ensure_personal_default(
    db: &PgPool,
    user: &str,
) -> Result<String, sqlx::Error> {
    match default_workspace(db, user).await? {
        Step::Use(Workspace::Personal { id }) => Ok(id),
        _ => Err(sqlx::Error::Protocol("No default workspace".into())),
    }
}

async fn find_default(db: &PgPool, user_id: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND is_default = true LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await
}

/// `routeWorkspace`: a space reaches only space routes, or a read/stop of a
/// session, agent or pipeline that lives in that space.
async fn route_workspace(
    db: &PgPool,
    user_id: &str,
    space: Workspace,
    method: &Method,
    path: &str,
    query: Option<&str>,
) -> Result<Step, sqlx::Error> {
    if is_space_route(path) {
        return Ok(Step::Use(space));
    }
    let Workspace::Shared { id: space_id, .. } = &space else {
        return Ok(Step::Use(space));
    };
    let target = space_target(method, path, query)
        .map_err(|()| sqlx::Error::Protocol("malformed agent id".into()))?;
    let (sql, id) = match &target {
        Some(Target::Session(id)) => (
            "SELECT workspace_id::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid LIMIT 1",
            id,
        ),
        Some(Target::Agent(id)) => (
            "SELECT workspace_id::text FROM agents WHERE id = $1 AND user_id = $2 LIMIT 1",
            id,
        ),
        Some(Target::Pipeline(id)) => (
            "SELECT workspace_id::text FROM pipelines WHERE id = $1::uuid AND user_id = $2::uuid LIMIT 1",
            id,
        ),
        None => return default_workspace(db, user_id).await,
    };
    let ws: Option<Option<String>> = sqlx::query_scalar(sql)
        .bind(id)
        .bind(user_id)
        .fetch_optional(db)
        .await?;
    if ws.flatten().as_deref() == Some(space_id.as_str()) {
        return Ok(Step::Use(space));
    }
    default_workspace(db, user_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    #[test]
    fn space_routes_match_whole_segments() {
        assert!(is_space_route("/api/notifications"));
        assert!(is_space_route("/api/notifications/x/read"));
        assert!(!is_space_route("/api/notificationsx"));
        assert!(!is_space_route("/api/settings"));
    }

    #[test]
    fn denied_exemptions() {
        assert!(is_denied_exempt(&Method::POST, "/api/auth/logout"));
        assert!(is_denied_exempt(&Method::GET, "/api/health/live"));
        assert!(is_denied_exempt(&Method::POST, "/api/me/workspaces"));
        assert!(is_denied_exempt(&Method::GET, "/api/spaces"));
        for (method, rest) in [
            (Method::GET, "/deletion"),
            (Method::POST, "/deletion/stop"),
            (Method::DELETE, ""),
        ] {
            let path = format!("/api/me/workspaces/{ID}{rest}");
            assert!(is_denied_exempt(&method, &path), "{path}");
        }
        assert!(!is_denied_exempt(
            &Method::POST,
            &format!("/api/me/workspaces/{ID}/stop")
        ));
        assert!(is_denied_exempt(&Method::GET, "/api/me/orgs"));
        assert!(is_denied_exempt(&Method::GET, "/api/remote-spaces"));
        assert!(!is_denied_exempt(&Method::GET, "/api/remote-spaces/x"));
        assert!(!is_denied_exempt(&Method::POST, "/api/spaces"));
        for path in [
            "/api/me/workspaces/overview",
            "/api/me/needs-you",
            "/api/me/sessions/0f8fad5b-d9cb-469f-a165-70867728950e/workspace",
        ] {
            assert!(is_denied_exempt(&Method::GET, path), "{path}");
            assert!(!is_denied_exempt(&Method::POST, path), "{path}");
        }
        assert!(!is_denied_exempt(&Method::GET, "/api/me/sessionsx"));
        assert!(!is_denied_exempt(&Method::GET, "/api/notifications"));
    }

    #[test]
    fn space_targets_follow_node_rules() {
        let t = |m: Method, p: &str, q: Option<&str>| space_target(&m, p, q).unwrap();
        assert_eq!(
            t(Method::GET, "/api/agents/a%20b/events", None),
            Some(Target::Agent("a b".into()))
        );
        assert_eq!(t(Method::GET, "/api/agents/activity", None), None);
        assert_eq!(
            t(Method::POST, "/api/agents/x/stop", None),
            Some(Target::Agent("x".into()))
        );
        assert_eq!(t(Method::POST, "/api/agents/x/other", None), None);
        assert_eq!(
            t(Method::DELETE, "/api/agents/x", None),
            Some(Target::Agent("x".into()))
        );
        assert_eq!(
            t(Method::POST, &format!("/api/pipelines/{ID}/pause"), None),
            Some(Target::Pipeline(ID.into()))
        );
        assert_eq!(t(Method::GET, "/api/pipelines/not-a-uuid", None), None);
        let q = format!("sessionId={ID}");
        assert_eq!(
            t(Method::GET, "/api/agents", Some(&q)),
            Some(Target::Session(ID.into()))
        );
        assert_eq!(t(Method::GET, "/api/agents", Some("sessionId=nope")), None);
        assert!(space_target(&Method::GET, "/api/agents/%E0%A4", None).is_err());
    }

    #[test]
    fn uuid_shape() {
        assert!(is_uuid(ID));
        assert!(is_uuid(&ID.to_uppercase()));
        assert!(!is_uuid("0f8fad5b-d9cb-469f-a165-70867728950"));
        assert!(!is_uuid("0f8fad5bxd9cb-469f-a165-70867728950e"));
    }
}
