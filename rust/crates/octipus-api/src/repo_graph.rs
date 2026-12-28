//! `loadRepoGraph` (src/core/repos/registry-service.ts): a user's stored
//! `workspace_repos` rows as one workspace sees them. A stored row grants no
//! filesystem access: a row is returned only while its `root_path` resolves
//! (symlinks followed) to a repository [`find_repo_roots`] still discovers
//! under the workspace's scan roots (`userScanRoots`). Removed repositories,
//! roots no longer configured and repos under another workspace's root stay
//! hidden.
//!
//! Personal workspaces only. A space's registry needs the member's role and
//! guest scope (`RepoOwner.space`), which only Node's membership reads give;
//! its callers (`/api/workspace` and `/api/knowledge` in a space) still go to
//! Node, so a space id is refused here as Node refuses one without them.

use std::collections::HashSet;

use octipus_tools::paths::resolve;
use octipus_tools::repos::{
    Dependency, Edge, GraphNode, build_repo_edges, find_ambiguous_packages, find_repo_roots,
};
use serde_json::Value;
use sqlx::PgPool;

use crate::pipeline::Failure;

/// The install's `workspace.*` paths as `getConfig()` has them.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePaths {
    /// `workspace.rootPath` (empty: `./workspace`).
    pub root: String,
    /// `workspace.additionalPaths`, as configured (resolved on use).
    pub additional: Vec<String>,
}

/// One `workspace_repos` row (`WorkspaceRepo`).
#[derive(Debug, Clone)]
pub struct Repo {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
    pub kind: String,
    pub languages: Vec<String>,
    pub package_name: Option<String>,
    pub dependencies: Vec<Dependency>,
    pub map_text: Option<String>,
    pub has_agents_md: bool,
    pub last_scanned_at: Option<String>,
}

impl Repo {
    /// `repoToGraphNode`.
    #[must_use]
    pub fn node(&self) -> GraphNode {
        GraphNode {
            id: self.id.clone(),
            name: self.name.clone(),
            package_name: self.package_name.clone(),
            dependencies: self.dependencies.clone(),
        }
    }
}

/// The registry as one workspace sees it (`loadRepoGraph`'s result).
#[derive(Debug, Clone)]
pub struct RepoGraph {
    /// Stored rows still discoverable, newest `updated_at` first.
    pub repos: Vec<Repo>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<Edge>,
    pub ambiguous_packages: Vec<String>,
}

/// `configuredDataRoot`.
#[must_use]
pub fn data_root(paths: &WorkspacePaths) -> String {
    resolve(&[if paths.root.is_empty() {
        "./workspace"
    } else {
        &paths.root
    }])
}

/// The scan roots of a personal workspace (`userScanRoots`): its files root
/// and every additional path.
#[must_use]
pub fn scan_roots_of(root: &str, paths: &WorkspacePaths) -> Vec<String> {
    let mut roots = vec![root.to_owned()];
    roots.extend(paths.additional.iter().map(|a| resolve(&[a])));
    roots
}

/// The personal files root of `workspace_id` (`WorkspaceFS.forPrincipal`
/// root, not created): `<dataRoot>/users/<user>/workspaces/<files_dir>/files`,
/// `default` without a workspace.
///
/// # Errors
/// Node's messages: a space (`spaceOf` without a membership), a workspace
/// that is not the user's or does not exist (`workspaceSegment`); a database
/// failure.
pub async fn personal_files_root(
    db: impl sqlx::PgExecutor<'_>,
    paths: &WorkspacePaths,
    user_id: &str,
    workspace_id: Option<&str>,
) -> Result<String, Failure> {
    let segment = match workspace_id.filter(|w| !w.is_empty()) {
        None => "default".to_owned(),
        Some(id) => {
            // `id::text` so an id that is not a uuid is "not loaded", as in
            // Node's map lookup, not a cast error.
            let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT user_id::text, files_dir FROM workspaces WHERE id::text = $1 AND kind <> 'deleting' LIMIT 1",
            )
            .bind(id)
            .fetch_optional(db)
            .await?;
            match row {
                // `noteWorkspaceRows`: a row without an owner is a space.
                Some((None, _)) => {
                    return Err(Failure::internal(
                        "The repo registry of a space needs your membership of it",
                    ));
                }
                Some((Some(owner), Some(dir))) if owner == user_id => dir,
                _ => {
                    return Err(Failure::internal(format!(
                        "workspace {id} of user {user_id} is not loaded; resolve it through the workspace manager first"
                    )));
                }
            }
        }
    };
    Ok(resolve(&[
        &data_root(paths),
        "users",
        user_id,
        "workspaces",
        &segment,
        "files",
    ]))
}

/// `loadRepoGraph({ userId, workspaceId })` for a personal workspace.
///
/// # Errors
/// See [`personal_files_root`]; a database failure.
pub async fn load_repo_graph(
    db: &PgPool,
    paths: &WorkspacePaths,
    user_id: &str,
    workspace_id: Option<&str>,
) -> Result<RepoGraph, Failure> {
    let root = personal_files_root(db, paths, user_id, workspace_id).await?;
    load_stored(db, user_id, &scan_roots_of(&root, paths)).await
}

/// The user's stored repos still discoverable under `roots`, with their
/// nodes, edges and ambiguous package names.
pub(crate) async fn load_stored(
    db: &PgPool,
    user_id: &str,
    roots: &[String],
) -> Result<RepoGraph, Failure> {
    let roots = roots.to_vec();
    // Directory walks and `realpath`s: off the async workers.
    let discoverable: HashSet<String> =
        tokio::task::spawn_blocking(move || find_repo_roots(&roots).into_iter().collect())
            .await
            .map_err(|e| Failure::internal(e.to_string()))?;
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT json_build_object('id', id, 'name', name, 'rootPath', root_path, 'remoteUrl', remote_url,
             'defaultBranch', default_branch, 'kind', kind, 'languages', languages, 'packageName', package_name,
             'dependencies', dependencies, 'repoMap', repo_map, 'hasAgentsMd', has_agents_md,
             'lastScannedAt', to_char(last_scanned_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
           FROM workspace_repos WHERE user_id = $1::uuid ORDER BY updated_at DESC"#,
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut repos = Vec::new();
    for row in rows {
        let v: Value = serde_json::from_str(&row).map_err(|e| Failure::internal(e.to_string()))?;
        let root_path = text(&v, "rootPath").unwrap_or_default();
        // `realpathSync`: a missing path or a dangling link hides the row.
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
    let ambiguous_packages = find_ambiguous_packages(&nodes);
    Ok(RepoGraph {
        repos,
        nodes,
        edges,
        ambiguous_packages,
    })
}
