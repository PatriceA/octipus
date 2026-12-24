//! The Files and Changes inspector uses recorded session paths as candidates,
//! then checks current filesystem and Git state. An event does not grant access.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::Path as FsPath;

use octipus_tools::paths::{is_inside, relative, resolve};
use octipus_tools::workspace_fs::WorkspaceFs;
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    MAX_DIFF, Out, Session, git, is_shared_workspace, is_ssh, made_media, not_found,
    porcelain_status, remote_unported, repo_root, session_environment, session_fs,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};

const PAGE_SIZE: usize = 40;
const EVIDENCE_BATCH: usize = 160;
const MAX_REPOS: usize = 12;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    path: String,
    display_path: String,
    group: String,
    status: String,
    evidence_id: String,
}

/// What the file view may read of a session; writes go through
/// [`session_fs`] alone.
pub(super) async fn file_access(
    state: &AppState,
    principal: &Principal,
    session: &Session,
) -> Out<WorkspaceFs> {
    let environment = session_environment(state, principal, session).await?;
    if is_ssh(environment.as_ref()) {
        return Err(remote_unported());
    }
    let extra: Vec<String> = super::super::setting(state, "workspace.additionalPaths")
        .await
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(|path| resolve(&[path]))
        .collect();
    let fs = session_fs(state, principal, session, &extra).await?;
    // Only a personal session without an environment has its files apart
    // from its project.
    let apart = environment.is_none()
        && crate::project_folder::named(&session.context()).is_some()
        && !is_shared_workspace(state.db()?, session.workspace_id()).await?;
    let media = if apart {
        made_media(state, session).await?
    } else {
        None
    };
    Ok(fs.with_extra(media.as_slice()))
}

async fn evidence(
    state: &AppState,
    session: &str,
    after: Option<i64>,
) -> Out<Vec<(i64, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT first_event_id, path, action FROM session_file_products
         WHERE session_id = $1::uuid AND ($2::bigint IS NULL OR first_event_id < $2)
         ORDER BY first_event_id DESC LIMIT $3",
    )
    .bind(session)
    .bind(after)
    .bind(i64::try_from(EVIDENCE_BATCH + 1).unwrap_or_default())
    .fetch_all(state.db()?)
    .await?)
}

fn product_path(fs: &WorkspaceFs, raw: &str) -> Option<String> {
    if raw.trim().is_empty() || raw.len() > 4096 {
        return None;
    }
    let path = fs.resolve(raw).ok()?;
    // Administrative Git files are not outputs.
    if FsPath::new(&path)
        .components()
        .any(|part| part.as_os_str() == ".git")
    {
        return None;
    }
    Some(path)
}

fn repo_candidate(fs: &WorkspaceFs, file: &str) -> Option<String> {
    for dir in FsPath::new(file).ancestors().skip(1).take(32) {
        let candidate = dir.to_str()?;
        // Never ask Git to discover a root above a permitted directory.
        let candidate = fs.resolve(candidate).ok()?;
        if FsPath::new(&candidate).join(".git").exists() {
            return Some(candidate);
        }
    }
    None
}

async fn checked_repo(fs: &WorkspaceFs, candidate: &str) -> Option<String> {
    let repo = repo_root(fs, candidate).await?;
    (fs.resolve(&repo).ok()? == repo).then_some(repo)
}

fn label(fs: &WorkspaceFs, repo: &str) -> String {
    if is_inside(&fs.root, repo) && repo != fs.root {
        relative(&fs.root, repo)
    } else if repo == fs.root {
        "Workspace repository".to_owned()
    } else {
        repo.to_owned()
    }
}

async fn git_items(repo: &str, paths: &HashMap<String, i64>, group: &str) -> Option<Vec<Item>> {
    let mut items = HashMap::new();
    if !paths.is_empty() {
        let mut args = vec![
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=all",
            "--",
        ];
        args.extend(paths.keys().map(String::as_str));
        let (ok, output) = git(repo, &args).await;
        if !ok {
            return None;
        }
        let status = String::from_utf8_lossy(&output);
        for row in status.split('\0') {
            let Some(path) = row.get(3..) else { continue };
            // A directory pathspec can match descendants. Only an evidenced
            // exact path can appear in the inspector.
            let Some(evidence_id) = paths.get(path) else {
                continue;
            };
            let absolute = resolve(&[repo, path]);
            let mut status = porcelain_status(&row[..2]);
            if status == "deleted" && FsPath::new(&absolute).is_file() {
                // A staged deletion can coexist with a recreated worktree file.
                status = "modified";
            }
            items
                .entry(path.to_owned())
                .and_modify(|item: &mut Item| {
                    if item.status == "untracked" && status != "untracked" {
                        status.clone_into(&mut item.status);
                    }
                })
                .or_insert_with(|| Item {
                    path: absolute,
                    display_path: path.to_owned(),
                    group: group.to_owned(),
                    status: status.to_owned(),
                    evidence_id: evidence_id.to_string(),
                });
        }
    }
    Some(items.into_values().collect())
}

fn file_item(fs: &WorkspaceFs, path: String, action: &str, evidence_id: i64) -> Item {
    let display_path = if is_inside(&fs.root, &path) {
        relative(&fs.root, &path)
    } else {
        path.clone()
    };
    let group = FsPath::new(&display_path)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map_or_else(
            || "Workspace".to_owned(),
            |dir| dir.to_string_lossy().into(),
        );
    Item {
        path,
        display_path,
        group,
        status: if action == "delete" {
            "restored"
        } else {
            action
        }
        .to_owned(),
        evidence_id: evidence_id.to_string(),
    }
}

async fn repository_items(
    fs: &WorkspaceFs,
    candidate: &str,
    paths: Vec<(String, i64)>,
) -> Option<Vec<Item>> {
    let repo = checked_repo(fs, candidate).await?;
    let paths = paths
        .into_iter()
        .filter(|(path, _)| path != &repo && is_inside(&repo, path))
        .map(|(path, recorded)| (relative(&repo, &path), recorded))
        .collect();
    let mut items = git_items(&repo, &paths, &label(fs, &repo)).await?;
    items.retain(|item| fs.resolve(&item.path).is_ok_and(|fresh| fresh == item.path));
    Some(items)
}

pub(super) async fn list(
    state: &AppState,
    fs: &WorkspaceFs,
    session: &str,
    query: &HashMap<String, String>,
    changes: bool,
) -> Out<Value> {
    let search = query
        .get("q")
        .map_or("", String::as_str)
        .trim()
        .to_lowercase();
    let after = query.get("after").and_then(|value| value.parse().ok());
    let raw = evidence(state, session, after).await?;
    let mut more = raw.len() > EVIDENCE_BATCH;
    let mut last = None;
    let mut limited = false;
    let mut seen = HashSet::new();
    let mut repositories: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    let mut parent_repositories = HashMap::new();
    let mut items = Vec::new();
    let mut matching = 0;
    for (evidence_id, recorded, action) in raw.iter().take(EVIDENCE_BATCH) {
        if matching == PAGE_SIZE {
            more = true;
            break;
        }
        let previous = last.replace(*evidence_id);
        let Some(path) = product_path(fs, recorded) else {
            continue;
        };
        if !search.is_empty() && !path.to_lowercase().contains(&search) {
            continue;
        }
        if !seen.insert(path.clone()) {
            continue;
        }
        if changes {
            if FsPath::new(&path).is_dir() {
                continue;
            }
            let Some(parent) = FsPath::new(&path).parent() else {
                continue;
            };
            let repo = if let Some(repo) = parent_repositories.get(parent) {
                repo
            } else {
                let found = repo_candidate(fs, &path);
                parent_repositories
                    .entry(parent.to_path_buf())
                    .or_insert(found)
            };
            let Some(repo) = repo else { continue };
            if repositories.len() == MAX_REPOS && !repositories.contains_key(repo) {
                more = true;
                last = previous;
                break;
            }
            repositories
                .entry(repo.clone())
                .or_default()
                .push((path, *evidence_id));
            matching += 1;
        } else if FsPath::new(&path).is_file() {
            items.push(file_item(fs, path, action, *evidence_id));
            matching += 1;
        }
    }
    for (candidate, paths) in repositories {
        if let Some(changes) = repository_items(fs, &candidate, paths).await {
            items.extend(changes);
        } else {
            limited = true;
        }
    }
    items.sort_by(|left, right| {
        (&left.group, &left.display_path, &left.path).cmp(&(
            &right.group,
            &right.display_path,
            &right.path,
        ))
    });
    let next = last.filter(|_| more).map(|id| id.to_string());
    Ok(json!({ "items": items, "nextCursor": next, "limited": limited }))
}

pub(super) async fn diff(
    state: &AppState,
    fs: &WorkspaceFs,
    session: &str,
    query_path: &str,
    evidence_id: i64,
) -> Out<Value> {
    let path = product_path(fs, query_path).ok_or_else(not_found)?;
    let recorded = sqlx::query_scalar::<_, String>(
        "SELECT path FROM session_file_products WHERE session_id = $1::uuid AND first_event_id = $2",
    )
    .bind(session)
    .bind(evidence_id)
    .fetch_optional(state.db()?)
    .await?;
    if recorded
        .as_deref()
        .and_then(|raw| product_path(fs, raw))
        .as_deref()
        != Some(path.as_str())
    {
        return Err(not_found());
    }
    let candidate = repo_candidate(fs, &path).ok_or_else(not_found)?;
    let repo = checked_repo(fs, &candidate).await.ok_or_else(not_found)?;
    if path == repo || !is_inside(&repo, &path) {
        return Err(not_found());
    }
    let relative_path = relative(&repo, &path);
    let paths = HashMap::from([(relative_path.clone(), evidence_id)]);
    let changes = git_items(&repo, &paths, "")
        .await
        .ok_or_else(|| Failure::internal("The repository status could not be read"))?;
    let change = changes.first().ok_or_else(not_found)?;
    let mut modified = Vec::new();
    if change.status != "deleted" {
        if product_path(fs, &path).as_deref() != Some(path.as_str())
            || !FsPath::new(&path).is_file()
        {
            return Err(not_found());
        }
        std::fs::File::open(&path)
            .and_then(|file| file.take((MAX_DIFF + 1) as u64).read_to_end(&mut modified))
            .map_err(|error| Failure::internal(error.to_string()))?;
    }
    let revision = format!("HEAD:{relative_path}");
    let (found, object) = git(
        &repo,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &revision,
        ],
    )
    .await;
    let object = String::from_utf8_lossy(&object);
    let object = object.trim();
    if found
        && (!matches!(object.len(), 40 | 64)
            || !object.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(Failure::internal("Invalid repository baseline object").into());
    }
    let mut original = Vec::new();
    let mut original_omitted = false;
    if found {
        let (ok, size) = git(&repo, &["--no-replace-objects", "cat-file", "-s", object]).await;
        let size = ok
            .then(|| String::from_utf8_lossy(&size).trim().parse::<usize>().ok())
            .flatten();
        let Some(size) = size else {
            return Err(Failure::internal("The repository baseline size could not be read").into());
        };
        original_omitted = size > MAX_DIFF;
        if !original_omitted {
            let (ok, data) =
                git(&repo, &["--no-replace-objects", "cat-file", "blob", object]).await;
            if !ok {
                return Err(Failure::internal("The repository baseline could not be read").into());
            }
            original = data;
        }
    }
    let binary = original.contains(&0) || modified.contains(&0);
    let truncated = original_omitted || original.len() > MAX_DIFF || modified.len() > MAX_DIFF;
    original.truncate(MAX_DIFF);
    modified.truncate(MAX_DIFF);
    Ok(json!({
        "path": relative_path, "status": change.status, "binary": binary, "truncated": truncated,
        "original": if binary || original_omitted { "".into() } else { String::from_utf8_lossy(&original) },
        "modified": if binary { "".into() } else { String::from_utf8_lossy(&modified) },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recorded_paths_find_nested_repositories_and_omit_other_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = WorkspaceFs::with_root(root.to_str().unwrap(), &[]);
        for name in ["first", "second"] {
            let repo = root.join(name);
            std::fs::create_dir(&repo).unwrap();
            let repo = repo.to_str().unwrap();
            assert!(git(repo, &["init", "-q"]).await.0);
            std::fs::write(FsPath::new(repo).join("exact [file].txt"), "one").unwrap();
            std::fs::write(FsPath::new(repo).join("unrelated.txt"), "two").unwrap();
            let path = product_path(&fs, &format!("{name}/exact [file].txt")).unwrap();
            assert_eq!(repo_candidate(&fs, &path).as_deref(), Some(repo));
            let paths = HashMap::from([("exact [file].txt".to_owned(), 1)]);
            let items = git_items(repo, &paths, name).await.unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].display_path, "exact [file].txt");
            assert_eq!(items[0].status, "untracked");
            std::fs::remove_file(FsPath::new(&path)).unwrap();
            assert!(git_items(repo, &paths, name).await.unwrap().is_empty());

            std::fs::write(&path, "original").unwrap();
            assert!(git(repo, &["add", "--", "exact [file].txt"]).await.0);
            assert!(
                git(
                    repo,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "commit",
                        "-qm",
                        "original"
                    ]
                )
                .await
                .0
            );
            assert!(git(repo, &["rm", "--", "exact [file].txt"]).await.0);
            std::fs::write(&path, "replacement").unwrap();
            let items = git_items(repo, &paths, name).await.unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].status, "modified");
        }

        let subfolder = root.join("first").join("guest");
        std::fs::create_dir(&subfolder).unwrap();
        let restricted = WorkspaceFs::with_root(subfolder.to_str().unwrap(), &[]);
        let candidate = product_path(&restricted, "recorded.txt").unwrap();
        assert_eq!(repo_candidate(&restricted, &candidate), None);
        assert!(product_path(&restricted, "../unrelated.txt").is_none());
        assert!(product_path(&fs, "first/.git/config").is_none());
    }
}
