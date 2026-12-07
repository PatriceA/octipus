//! `/api/workspace` (`workspaceRoutes`, src/api/routes/workspace.ts): the
//! request's files root, the install's workspace paths (admins), project
//! folders under the root and the repo registry (`registry-service.ts`,
//! scanning in [`octipus_tools::repos`]).
//!
//! Requests acting in a space are Node's ([`node_scope`]): the space's
//! files root, a guest's folders and the space roles come from Node's
//! membership reads. A scan is Node's while an embedding model is configured
//! (Rust has no embedding client; `indexRepoKnowledge` would embed the repo
//! map and AGENTS.md); without one it records the repo for the catch-up as
//! Node does.

use std::collections::HashSet;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_models::js;
use octipus_tools::paths::resolve;
use octipus_tools::repos::{
    Dependency, Edge, GraphNode, build_repo_edges, dependencies_of, dependents_of,
    find_ambiguous_packages, find_repo_roots, index_repo_symbols, redact_remote_url, scan_roots,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};

/// System directories never used as workspace paths (`DENIED_PATHS`).
const DENIED_PATHS: [&str; 16] = [
    "/", "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/opt", "/proc", "/root", "/run",
    "/sbin", "/srv", "/sys", "/usr", "/var",
];

// ── hand-over ────────────────────────────────────────────────────────────

/// A request acting in a space (see module docs).
pub(crate) fn node_scope(path: &str, principal: &Principal) -> bool {
    path.strip_prefix("/api/workspace")
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        && matches!(principal.workspace, Some(Workspace::Shared { .. }))
}

/// Whether the front buffers the body (`rest` follows `/api/workspace`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    matches!(
        (method.as_str(), rest),
        ("PUT", "") | ("POST", "/validate" | "/repositories")
    )
}

/// Whether Node answers: a percent escape, a body that is not plain JSON, a
/// path setting whose boot check Rust does not reproduce for the value, or a
/// scan while an embedding model is configured.
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') {
        return true;
    }
    if reads_body(method, rest) {
        let Some(json) = super::settings::json_body(headers, body) else {
            return true;
        };
        if *method == Method::PUT {
            let Some(reg) = crate::settings_registry::registry() else {
                return true;
            };
            for (field, key) in [
                ("rootPath", "workspace.rootPath"),
                ("additionalPaths", "workspace.additionalPaths"),
            ] {
                if let Some(v) = json.get(field)
                    && reg.def(key).is_none_or(|d| d.set_error(v).is_err())
                {
                    return true;
                }
            }
        }
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if *method == Method::POST && rest == "/repos/scan" {
        return super::knowledge::embedding_on(db).await.unwrap_or(true);
    }
    false
}

// ── helpers ──────────────────────────────────────────────────────────────

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

fn unauthenticated() -> Reply {
    status(StatusCode::UNAUTHORIZED, "Authentication required")
}

fn admin_required() -> Reply {
    status(StatusCode::FORBIDDEN, "Admin privileges required")
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// The install's `workspace.*` paths as `getConfig()` has them.
struct Paths {
    root: String,
    additional: Vec<String>,
}

async fn config_paths(native: &Native) -> Result<Paths, Failure> {
    let snap = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let root = snap
        .service
        .get("workspace.rootPath")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let additional = snap
        .service
        .get("workspace.additionalPaths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Paths { root, additional })
}

/// `configuredDataRoot`.
fn data_root(paths: &Paths) -> String {
    resolve(&[if paths.root.is_empty() {
        "./workspace"
    } else {
        &paths.root
    }])
}

/// The personal files root of the request (`WorkspaceFS.forPrincipal`):
/// `<dataRoot>/users/<user>/workspaces/<files_dir>/files`, created when
/// missing (`ensureRootSync`).
async fn files_root(
    db: &PgPool,
    paths: &Paths,
    user: &str,
    p: &Principal,
) -> Result<String, Failure> {
    let segment = match &p.workspace {
        Some(Workspace::Personal { id }) => sqlx::query_scalar::<_, String>(
            "SELECT files_dir FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid",
        )
        .bind(id)
        .bind(user)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| Failure::internal(format!("workspace {id} of user {user} is not loaded")))?,
        _ => "default".to_owned(),
    };
    let root = resolve(&[
        &data_root(paths),
        "users",
        user,
        "workspaces",
        &segment,
        "files",
    ]);
    std::fs::create_dir_all(&root).map_err(|e| Failure::internal(e.to_string()))?;
    Ok(root)
}

fn workspace_id(p: &Principal) -> Option<&str> {
    match &p.workspace {
        Some(Workspace::Personal { id }) => Some(id),
        _ => None,
    }
}

/// `isPathDenied`.
fn path_denied(resolved: &str) -> bool {
    if resolved.starts_with("/tmp/assistant-") {
        return false;
    }
    DENIED_PATHS
        .iter()
        .any(|d| resolved == *d || resolved.starts_with(&format!("{}/", d.trim_end_matches('/'))))
}

fn is_dir(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

fn exists(p: &str) -> bool {
    FsPath::new(p).exists()
}

/// `os.homedir()`: `$HOME`.
fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".to_owned())
}

/// An optional `t.String()` member; `None` when absent.
fn opt_string<'a>(b: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid()),
    }
}

fn body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid()),
    }
}

// ── GET/PUT /api/workspace, POST /validate ──────────────────────────────

/// `GET /api/workspace`: the request's files root; an admin also gets the
/// install's additional paths.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let root = files_root(&native.db, &paths, &user.id, &p).await?;
    let mut out = Map::new();
    out.insert("rootPath".into(), Value::from(root));
    if user.is_admin {
        let additional: Vec<String> = paths.additional.iter().map(|a| resolve(&[a])).collect();
        out.insert("additionalPaths".into(), json!(additional));
    }
    Ok(Reply::ok(Value::Object(out)))
}

/// `PUT /api/workspace` (admins): checks then stores `workspace.rootPath`
/// and `workspace.additionalPaths` through the settings service.
pub(crate) async fn put(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let root_path = opt_string(&b, "rootPath")?;
    let additional: Option<Vec<&str>> = match b.get("additionalPaths") {
        None => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| v.as_str().ok_or_else(invalid))
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => return Err(invalid()),
    };
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    if !user.is_admin {
        return Ok(admin_required());
    }
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let user_home = home();
    if let Some(raw) = root_path {
        let resolved = resolve(&[raw]);
        if path_denied(&resolved) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Denied path: {raw} — system directories cannot be used as workspace root"
                ),
            ));
        }
        if !resolved.starts_with(&user_home) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Invalid path: {raw} — workspace root must be under user home ({user_home})"
                ),
            ));
        }
        if !is_dir(&resolved) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!("Invalid path: {raw} (does not exist or is not a directory)"),
            ));
        }
    }
    let workspace_root = resolve(&[root_path.unwrap_or(&paths.root)]);
    for raw in additional.iter().flatten() {
        let resolved = resolve(&[raw]);
        if path_denied(&resolved) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Denied path: {raw} — system directories cannot be added as workspace paths"
                ),
            ));
        }
        if !resolved.starts_with(&workspace_root) && !resolved.starts_with(&user_home) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Invalid path: {raw} — must be under workspace root ({workspace_root}) or user home ({user_home})"
                ),
            ));
        }
        if !is_dir(&resolved) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!("Invalid path: {raw} (does not exist or is not a directory)"),
            ));
        }
    }
    let c = super::settings::ctx(&state).await?;
    if let Some(raw) = root_path
        && let Err(err) = c
            .set("workspace.rootPath", Value::from(raw), &user.id)
            .await?
    {
        return Err(Failure::internal(err));
    }
    if let Some(list) = &additional
        && let Err(err) = c
            .set("workspace.additionalPaths", json!(list), &user.id)
            .await?
    {
        return Err(Failure::internal(err));
    }
    c.settle().await;
    // `getConfig()` after the hot reload: the values just written.
    let root = root_path.map_or_else(|| paths.root.clone(), str::to_owned);
    let additional: Vec<String> = additional.map_or_else(
        || paths.additional.iter().map(|a| resolve(&[a])).collect(),
        |l| l.iter().map(|a| resolve(&[a])).collect(),
    );
    Ok(Reply::ok(
        json!({ "rootPath": resolve(&[&root]), "additionalPaths": additional }),
    ))
}

/// `POST /api/workspace/validate` (admins): whether a path is a directory.
pub(crate) async fn validate(
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let Some(Value::String(path)) = b.get("path") else {
        return Err(invalid());
    };
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    if !user.is_admin {
        return Ok(admin_required());
    }
    let resolved = resolve(&[path]);
    let present = exists(&resolved);
    let directory = present && is_dir(&resolved);
    Ok(Reply::ok(json!({
        "path": resolved, "exists": present, "isDirectory": directory, "valid": present && directory,
    })))
}

// ── project folders ──────────────────────────────────────────────────────

/// `GET /api/workspace/repositories`: the root's visible directories.
pub(crate) async fn repositories(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let root = files_root(&native.db, &paths, &user.id, &p).await?;
    // `readdirSync`: libuv's scandir sorts by `strcmp`.
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .map_err(|e| Failure::internal(e.to_string()))?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let repositories: Vec<Value> = names
        .into_iter()
        .filter(|n| !n.starts_with('.'))
        .filter_map(|n| {
            let path = format!("{root}/{n}");
            is_dir(&path).then(|| {
                let git = exists(&format!("{path}/.git"));
                json!({ "name": n, "path": path, "isGit": git })
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "repositories": repositories })))
}

// The checks of Node's route, in its order.
#[allow(clippy::too_many_lines)]
/// `POST /api/workspace/repositories`: a new folder (optionally `git init`)
/// under the root, or under a chosen parent inside an allowed root.
pub(crate) async fn create_repository(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let name = match b.get("name") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Err(invalid()),
    };
    let parent = opt_string(&b, "parentPath")?;
    let init_git = match b.get("initGit") {
        None => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return Err(invalid()),
    };
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let root = files_root(&native.db, &paths, &user.id, &p).await?;
    let mut allowed = vec![root.clone()];
    if user.is_admin {
        allowed.extend(paths.additional.iter().map(|a| resolve(&[a])));
    }
    let within = |path: &str| {
        allowed
            .iter()
            .any(|r| path == r || path.starts_with(&format!("{r}/")))
    };
    let outside = || {
        status(
            StatusCode::BAD_REQUEST,
            "Parent folder must be the workspace root or an additional path (or a subfolder of one)",
        )
    };
    let mut parent_path = root.clone();
    if let Some(raw) = parent.filter(|p| !p.is_empty()) {
        // Lexical containment before any stat of a caller-chosen path.
        if !within(&resolve(&[raw])) {
            return Ok(outside());
        }
        if !is_dir(raw) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                "Parent folder does not exist or is not a directory",
            ));
        }
        let Ok(candidate) = std::fs::canonicalize(resolve(&[raw])) else {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                "Parent folder could not be resolved",
            ));
        };
        let candidate = candidate.to_string_lossy().into_owned();
        if !within(&candidate) || path_denied(&candidate) {
            return Ok(outside());
        }
        parent_path = candidate;
    }
    if name.contains(['\0', '/', '\\']) {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Invalid repository name: must not contain path separators or null bytes",
        ));
    }
    if name == "." || name == ".." {
        return Ok(status(StatusCode::BAD_REQUEST, "Invalid repository name"));
    }
    let repo_path = resolve(&[&parent_path, name]);
    if repo_path != format!("{parent_path}/{name}")
        || !repo_path.starts_with(&format!("{parent_path}/"))
    {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Invalid repository name: resolves outside the parent folder",
        ));
    }
    if exists(&repo_path) {
        return Ok(status(StatusCode::CONFLICT, "Directory already exists"));
    }
    let created = std::fs::create_dir_all(&repo_path)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            if !init_git {
                return Ok(());
            }
            // `execSync('git init')`: through the shell, output not shown.
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", "git init"])
                .current_dir(&repo_path)
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "Command failed: git init\n{}",
                    String::from_utf8_lossy(&out.stderr)
                ))
            }
        });
    if let Err(message) = created {
        return Ok(status(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Failed to create repository: {message}"),
        ));
    }
    Ok(Reply::ok(
        json!({ "name": name, "path": repo_path, "isGit": init_git }),
    ))
}

// ── repo registry ────────────────────────────────────────────────────────

/// One `workspace_repos` row (`WorkspaceRepo`).
struct Repo {
    id: String,
    name: String,
    root_path: String,
    remote_url: Option<String>,
    default_branch: Option<String>,
    kind: String,
    languages: Vec<String>,
    package_name: Option<String>,
    dependencies: Vec<Dependency>,
    map_text: Option<String>,
    has_agents_md: bool,
    last_scanned_at: Option<String>,
}

impl Repo {
    fn node(&self) -> GraphNode {
        GraphNode {
            id: self.id.clone(),
            name: self.name.clone(),
            package_name: self.package_name.clone(),
            dependencies: self.dependencies.clone(),
        }
    }
}

/// The scan roots of a personal workspace (`userScanRoots`): its files root
/// and every additional path.
fn scan_roots_of(root: &str, paths: &Paths) -> Vec<String> {
    let mut roots = vec![root.to_owned()];
    roots.extend(paths.additional.iter().map(|a| resolve(&[a])));
    roots
}

/// The registry as one workspace sees it: repos, nodes, edges, ambiguous packages.
type Graph = (Vec<Repo>, Vec<GraphNode>, Vec<Edge>, Vec<String>);

/// `loadRepoGraph`: the user's stored repos (newest first) still
/// discoverable under the roots, their nodes and edges.
async fn load_graph(db: &PgPool, user: &str, roots: &[String]) -> Result<Graph, Failure> {
    let discoverable: HashSet<String> = find_repo_roots(roots).into_iter().collect();
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT json_build_object('id', id, 'name', name, 'rootPath', root_path, 'remoteUrl', remote_url,
             'defaultBranch', default_branch, 'kind', kind, 'languages', languages, 'packageName', package_name,
             'dependencies', dependencies, 'repoMap', repo_map, 'hasAgentsMd', has_agents_md,
             'lastScannedAt', to_char(last_scanned_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
           FROM workspace_repos WHERE user_id = $1::uuid ORDER BY updated_at DESC"#,
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut repos = Vec::new();
    for row in rows {
        let v: Value = serde_json::from_str(&row).map_err(|e| Failure::internal(e.to_string()))?;
        let root_path = text(&v, "rootPath").unwrap_or_default();
        let found = std::fs::canonicalize(&root_path)
            .is_ok_and(|p| discoverable.contains(p.to_string_lossy().as_ref()));
        if !found {
            continue;
        }
        repos.push(Repo {
            id: text(&v, "id").unwrap_or_default(),
            name: text(&v, "name").unwrap_or_default(),
            root_path,
            remote_url: text(&v, "remoteUrl"),
            default_branch: text(&v, "defaultBranch"),
            kind: text(&v, "kind").unwrap_or_default(),
            languages: v["languages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            package_name: text(&v, "packageName"),
            dependencies: v["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| Dependency {
                    name: d["name"].as_str().unwrap_or_default().to_owned(),
                    version: d["version"].as_str().unwrap_or_default().to_owned(),
                    manifest: d["manifest"].as_str().unwrap_or_default().to_owned(),
                })
                .collect(),
            map_text: text(&v, "repoMap"),
            has_agents_md: v["hasAgentsMd"].as_bool().unwrap_or(false),
            last_scanned_at: text(&v, "lastScannedAt"),
        });
    }
    let nodes: Vec<GraphNode> = repos.iter().map(Repo::node).collect();
    let edges = build_repo_edges(&nodes);
    let ambiguous = find_ambiguous_packages(&nodes);
    Ok((repos, nodes, edges, ambiguous))
}

/// `GET /api/workspace/repos`: the registry as summaries with its edges.
pub(crate) async fn repos(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let root = files_root(&native.db, &paths, &user.id, &p).await?;
    let (repos, _, edges, ambiguous) =
        load_graph(&native.db, &user.id, &scan_roots_of(&root, &paths)).await?;
    let summaries: Vec<Value> = repos
        .iter()
        .map(|r| {
            // `toRepoSummary`, `packageName` left out when null, then `lastScannedAt`.
            let mut m = Map::new();
            m.insert("id".into(), Value::from(r.id.as_str()));
            m.insert("name".into(), Value::from(r.name.as_str()));
            m.insert("kind".into(), Value::from(r.kind.as_str()));
            m.insert("languages".into(), json!(r.languages));
            m.insert("path".into(), Value::from(r.root_path.as_str()));
            if let Some(pkg) = &r.package_name {
                m.insert("packageName".into(), Value::from(pkg.as_str()));
            }
            m.insert("hasAgentsMd".into(), Value::Bool(r.has_agents_md));
            m.insert(
                "dependents".into(),
                Value::from(edges.iter().filter(|e| e.to == r.id).count()),
            );
            m.insert(
                "dependencies".into(),
                Value::from(edges.iter().filter(|e| e.from == r.id).count()),
            );
            m.insert("lastScannedAt".into(), json!(r.last_scanned_at));
            Value::Object(m)
        })
        .collect();
    let edges: Vec<Value> = edges
        .iter()
        .map(|e| json!({ "from": e.from, "to": e.to, "via": e.via, "version": e.version }))
        .collect();
    Ok(Reply::ok(
        json!({ "repos": summaries, "ambiguousPackages": ambiguous, "edges": edges }),
    ))
}

/// `GET /api/workspace/repos/{id}`: one repo with its in-registry neighbours.
pub(crate) async fn repo(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let paths = config_paths(native).await?;
    let root = files_root(&native.db, &paths, &user.id, &p).await?;
    let (repos, nodes, edges, ambiguous) =
        load_graph(&native.db, &user.id, &scan_roots_of(&root, &paths)).await?;
    let Some(r) = repos.iter().find(|r| r.id == id) else {
        return Ok(status(StatusCode::NOT_FOUND, "Repo not found"));
    };
    let brief = |list: Vec<&GraphNode>| -> Vec<Value> {
        list.iter()
            .map(|n| json!({ "id": n.id, "name": n.name }))
            .collect()
    };
    Ok(Reply::ok(json!({
        "id": r.id,
        "ambiguousPackages": ambiguous,
        "name": r.name,
        "kind": r.kind,
        "path": r.root_path,
        "languages": r.languages,
        "packageName": r.package_name,
        // Never the credentials a remote URL may carry, whoever asks.
        "remoteUrl": redact_remote_url(r.remote_url.as_deref()),
        "defaultBranch": r.default_branch,
        "hasAgentsMd": r.has_agents_md,
        "repoMap": r.map_text,
        "lastScannedAt": r.last_scanned_at,
        "dependencies": brief(dependencies_of(&r.id, &nodes, &edges)),
        "dependents": brief(dependents_of(&r.id, &nodes, &edges)),
    })))
}

/// `POST /api/workspace/repos/scan` (`scanUserRepos`, without an embedding
/// model: see the module docs).
pub(crate) async fn scan(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let db = &native.db;
    let paths = config_paths(native).await?;
    let root = files_root(db, &paths, &user.id, &p).await?;
    let roots = scan_roots_of(&root, &paths);
    let workspace = workspace_id(&p);
    let scan_roots_owned = roots.clone();
    let scanned = tokio::task::spawn_blocking(move || {
        scan_roots(&scan_roots_owned)
            .into_iter()
            .map(|r| {
                let index = index_repo_symbols(&r.root_path);
                (r, index)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?;
    let count = scanned.len();
    for (r, index) in scanned {
        let deps: Vec<Value> = r.dependencies.iter().map(Dependency::to_json).collect();
        let id: String = sqlx::query_scalar(
            "INSERT INTO workspace_repos (user_id, workspace_id, name, root_path, remote_url, default_branch, kind,
               languages, package_name, dependencies, repo_map, symbol_index, has_agents_md, last_scanned_at)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10::jsonb, $11, $12::jsonb, $13, now())
             ON CONFLICT (user_id, root_path) DO UPDATE SET name = EXCLUDED.name, workspace_id = EXCLUDED.workspace_id,
               remote_url = EXCLUDED.remote_url, default_branch = EXCLUDED.default_branch, kind = EXCLUDED.kind,
               languages = EXCLUDED.languages, package_name = EXCLUDED.package_name,
               dependencies = EXCLUDED.dependencies, repo_map = EXCLUDED.repo_map,
               symbol_index = EXCLUDED.symbol_index, has_agents_md = EXCLUDED.has_agents_md,
               last_scanned_at = EXCLUDED.last_scanned_at, updated_at = now()
             RETURNING id::text",
        )
        .bind(&user.id)
        .bind(workspace)
        .bind(&r.name)
        .bind(&r.root_path)
        .bind(redact_remote_url(r.remote_url.as_deref()))
        .bind(&r.default_branch)
        .bind(r.kind)
        .bind(&r.languages)
        .bind(&r.package_name)
        .bind(js::stringify(&Value::Array(deps)))
        .bind(&r.repo_map)
        .bind(js::stringify(&index))
        .bind(r.has_agents_md)
        .fetch_one(db)
        .await?;
        // `indexRepoKnowledge` without an embedding model: `recordSkipped`.
        sqlx::query(
            "INSERT INTO index_backlog (kind, source_id, owner_user_id, workspace_id, purpose, metadata)
             VALUES ('repo', $1, $2::uuid, $3::uuid, NULL, '{}'::jsonb)
             ON CONFLICT (kind, source_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id,
               workspace_id = EXCLUDED.workspace_id, purpose = NULL, metadata = '{}'::jsonb,
               attempts = 0, last_error = NULL",
        )
        .bind(&id)
        .bind(&user.id)
        .bind(workspace)
        .execute(db)
        .await?;
    }
    tracing::info!(
        user_id = user.id,
        scanned = count,
        roots = roots.len(),
        "repo registry scan complete"
    );
    let (repos, ..) = load_graph(db, &user.id, &roots).await?;
    let list: Vec<Value> = repos
        .iter()
        .map(|r| json!({ "id": r.id, "name": r.name, "kind": r.kind }))
        .collect();
    Ok(Reply::ok(json!({ "scanned": list.len(), "repos": list })))
}

/// `DELETE /api/workspace/repos/{id}`: the row and every embedding attached
/// to it, under the row lock (`deleteById`).
pub(crate) async fn delete_repo(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let mut tx = state.db()?.begin().await?;
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM workspace_repos WHERE user_id = $1::uuid AND id = $2::uuid LIMIT 1 FOR UPDATE",
    )
    .bind(&user.id)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        tx.rollback().await?;
        return Ok(status(StatusCode::NOT_FOUND, "Repo not found"));
    }
    sqlx::query("DELETE FROM embeddings WHERE repo_id = $1::uuid")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    let deleted =
        sqlx::query("DELETE FROM workspace_repos WHERE user_id = $1::uuid AND id = $2::uuid")
            .bind(&user.id)
            .bind(&id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    tx.commit().await?;
    if deleted == 0 {
        return Ok(status(StatusCode::NOT_FOUND, "Repo not found"));
    }
    Ok(Reply::ok(json!({ "deleted": true })))
}
