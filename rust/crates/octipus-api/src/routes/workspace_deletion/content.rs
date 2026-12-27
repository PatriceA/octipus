//! What belongs to a workspace and what stays: the numbers its owner is shown
//! and agrees to, and the digest that says whether they still hold.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{AssertSqlSafe, PgConnection};

use super::files::{self, Tree};
use crate::pipeline::Failure;

/// One kind of entry that is deleted: the rows `x` of `from`, `$1` being the
/// workspace.
struct Counted {
    kind: &'static str,
    from: &'static str,
    /// What changes with the content of a row.
    stamp: &'static str,
    /// Whether a new or changed row asks for the owner's agreement again.
    /// Not what arrives by itself: it would never be reached.
    agreed: bool,
}

const fn counted(kind: &'static str, from: &'static str) -> Counted {
    Counted {
        kind,
        from,
        stamp: "''",
        agreed: true,
    }
}

const fn stamped(kind: &'static str, from: &'static str, stamp: &'static str) -> Counted {
    Counted {
        kind,
        from,
        stamp,
        agreed: true,
    }
}

const fn arriving(kind: &'static str, from: &'static str) -> Counted {
    Counted {
        kind,
        from,
        stamp: "''",
        agreed: false,
    }
}

/// Not a chat's `updated_at`: every message changes it.
fn all() -> Vec<Counted> {
    const UPDATED: &str = "x.updated_at::text";
    vec![
        counted("chats", "sessions x WHERE x.workspace_id = $1::uuid AND x.kind <> 'automation'"),
        arriving("runs", "sessions x WHERE x.workspace_id = $1::uuid AND x.kind = 'automation'"),
        stamped("notes", "notes x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("documents", "documents x WHERE x.workspace_id = $1::uuid", "x.processed_at::text"),
        stamped("tasks", "tasks x WHERE x.workspace_id = $1::uuid", UPDATED),
        counted("taskLists", "task_lists x WHERE x.workspace_id = $1::uuid"),
        stamped("memoryFacts", "memories x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("artifacts", "artifacts x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("schedules", SCHEDULES, UPDATED),
        stamped(
            "pipelines",
            "pipelines x WHERE x.workspace_id = $1::uuid
                OR x.session_id IN (SELECT s.id FROM sessions s WHERE s.workspace_id = $1::uuid)",
            UPDATED,
        ),
        stamped("secrets", "vault x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("mailAccounts", "mail_accounts x WHERE x.workspace_id = $1::uuid", UPDATED),
        arriving(
            "mailMessages",
            "mail_messages x WHERE x.workspace_id = $1::uuid
                OR x.account_id IN (SELECT m.id FROM mail_accounts m WHERE m.workspace_id = $1::uuid)",
        ),
        stamped("contacts", "contacts x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("cases", "cases x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("records", "records x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped(
            "recordsElsewhere",
            "records x JOIN record_types t ON t.id = x.type_id
              WHERE t.workspace_id = $1::uuid AND x.workspace_id IS DISTINCT FROM $1::uuid",
            UPDATED,
        ),
        stamped("recordTypes", "record_types x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("repositories", REPOSITORIES, UPDATED),
        stamped("companionGoals", "companion_goals x WHERE x.workspace_id = $1::uuid", UPDATED),
        stamped("channelLinks", "group_channels x WHERE x.workspace_id = $1::uuid", UPDATED),
        counted(
            "shareLinks",
            "artifact_share_links x JOIN artifacts a ON a.id = x.artifact_id WHERE a.workspace_id = $1::uuid",
        ),
        counted(
            "shareLinks",
            "form_links x JOIN record_types t ON t.id = x.record_type_id WHERE t.workspace_id = $1::uuid",
        ),
    ]
}

/// Its schedules, and those an agent of its chats proposed and nobody answered.
pub(super) const SCHEDULES: &str = "hooks x WHERE x.workspace_id = $1::uuid OR (NOT x.is_enabled AND
    x.trigger_config->'proposal'->>'sessionId' IN (SELECT s.id::text FROM sessions s WHERE s.workspace_id = $1::uuid))";
/// A record of a type that goes cannot stay, wherever it was filed.
pub(super) const RECORDS: &str = "records x WHERE x.workspace_id = $1::uuid
    OR x.type_id IN (SELECT t.id FROM record_types t WHERE t.workspace_id = $1::uuid)";
/// Not one another workspace's project lists too: its row moves there.
const REPOSITORIES: &str = "workspace_repos x WHERE x.workspace_id = $1::uuid AND NOT EXISTS
    (SELECT 1 FROM workspace_project_repos o JOIN workspaces ow ON ow.id = o.workspace_id
      WHERE o.workspace_id <> x.workspace_id AND ow.user_id = x.user_id AND ow.kind = 'personal' AND o.root_path = x.root_path)";

/// The workspace as far as its deletion needs it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(super) struct Target {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub files_dir: String,
}

/// Where the workspace's files are, and what the settings say about it: read
/// before a transaction starts.
#[derive(Clone, Debug)]
pub(super) struct Places {
    /// `<rootPath>/users/<user>/workspaces/<files_dir>`.
    pub home: PathBuf,
    /// `<documentsPath>/users/<user>/workspaces/<id>`.
    pub documents: PathBuf,
    pub documents_root: PathBuf,
    pub bundles: PathBuf,
    /// The user's execution environments of this workspace, by id.
    pub environments: Vec<String>,
    /// The folders of every other environment on this machine.
    pub other_roots: Vec<String>,
    /// The folders of the user's environments on this machine.
    pub own_roots: Vec<String>,
    /// The user's environments on other machines that the workspace can use.
    pub remote: Vec<Remote>,
    /// The server keeps backups.
    pub backups: bool,
}

/// An execution environment on another machine.
#[derive(Clone, Debug)]
pub(super) struct Remote {
    pub id: String,
    pub name: String,
    pub roots: Vec<String>,
}

/// The folder that turns without a workspace and command-line agents in shared
/// spaces work in, whoever's default workspace it was made for.
const SHARED_DIR: &str = "default";

impl Places {
    /// The folder of the workspace is not its alone.
    pub fn home_is_shared(&self) -> bool {
        self.home.ends_with(SHARED_DIR)
    }

    /// The folders that go, but for what is kept in them.
    pub fn homes(&self, id: &str) -> Vec<PathBuf> {
        // A turn that had no row for the workspace any more used a folder of
        // its id.
        let mut homes = vec![self.home.with_file_name(id), self.documents.clone()];
        if !self.home_is_shared() && !homes.contains(&self.home) {
            homes.push(self.home.clone());
        }
        homes
    }

    /// Whether a chat with this environment and folder works on another
    /// machine.
    pub fn is_remote(&self, environment: Option<&str>, folder: &str) -> bool {
        self.remote.iter().any(|r| match environment {
            Some(id) => id == r.id,
            None => r.roots.iter().any(|r| Path::new(folder).starts_with(r)),
        })
    }
}

/// What the preview shows, and the digest of what is agreed to.
pub(super) struct Preview {
    pub digest: String,
    pub counts: Vec<(String, i64)>,
    pub body: Value,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The counts, without zeros.
async fn counts(
    c: &mut PgConnection,
    ws: &str,
    environments: &[String],
    hash: &mut Sha256,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let mut out: Vec<(String, i64)> = Vec::new();
    for k in all() {
        let ids = if k.agreed {
            format!(
                "encode(sha256(convert_to(coalesce(string_agg(x.id::text || ' ' || coalesce({}, ''), ',' ORDER BY x.id), ''), 'UTF8')), 'hex')",
                k.stamp
            )
        } else {
            "''".to_owned()
        };
        let (count, digest): (i64, String) = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT count(*), {ids} FROM {}",
            k.from
        )))
        .bind(ws)
        .fetch_one(&mut *c)
        .await?;
        if k.agreed {
            hash.update(format!("{}:{count}:{digest}\n", k.kind));
        }
        match out.iter_mut().find(|(kind, _)| kind == k.kind) {
            Some((_, n)) => *n += count,
            None => out.push((k.kind.to_owned(), count)),
        }
        if k.kind == "repositories" {
            hash.update(format!("environments:{}\n", environments.join(",")));
            out.push((
                "environments".into(),
                i64::try_from(environments.len()).unwrap_or(i64::MAX),
            ));
        }
    }
    out.retain(|(_, n)| *n > 0);
    Ok(out)
}

/// What something else uses in `homes`, or a home itself: another workspace,
/// an entry for everything, an environment or a chat that stays. It is not the
/// workspace's alone, so it stays; a folder in a repository with all of that.
pub(super) async fn shared_folders(
    c: &mut PgConnection,
    ws: &str,
    homes: &[PathBuf],
    other_roots: &[String],
) -> Result<Vec<PathBuf>, sqlx::Error> {
    let homes = files::both(homes);
    let mut found: Vec<PathBuf> = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT path FROM (
           SELECT root_path AS path FROM workspace_project_repos WHERE workspace_id <> $1::uuid
           UNION ALL SELECT root_path FROM workspace_repos WHERE workspace_id IS DISTINCT FROM $1::uuid
           UNION ALL SELECT path FROM scan_folders WHERE workspace_id IS DISTINCT FROM $1::uuid
           UNION ALL SELECT context->>'projectPath' FROM sessions
              WHERE workspace_id IS DISTINCT FROM $1::uuid AND context ? 'projectPath'
           UNION ALL SELECT storage_path FROM documents WHERE workspace_id IS DISTINCT FROM $1::uuid) p
          WHERE EXISTS (SELECT 1 FROM unnest($2::text[]) h WHERE path = h OR starts_with(path, h || '/'))",
    )
    .bind(ws)
    .bind(homes.iter().map(|h| h.to_string_lossy()).collect::<Vec<_>>())
    .fetch_all(c)
    .await?
    .into_iter()
    .map(PathBuf::from)
    .collect();
    found.extend(other_roots.iter().map(PathBuf::from));
    Ok(whole(found, &homes))
}

/// Those of `paths` that are in one of `homes`, each as the outermost
/// repository around it there, and none twice.
fn whole(paths: Vec<PathBuf>, homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths
        .into_iter()
        .filter_map(|p| {
            let home = homes.iter().find(|h| p.starts_with(h))?;
            let root = p
                .ancestors()
                .take_while(|a| a.starts_with(home))
                .filter(|a| files::is_repository(a).unwrap_or(true))
                .last();
            Some(root.map_or_else(|| p.clone(), Path::to_owned))
        })
        .collect();
    out.sort_unstable();
    // Sorted by component, so what is in a folder follows it.
    out.dedup_by(|inner, outer| inner.starts_with(outer));
    out
}

/// What stays in the folders that go: what something else uses, and the
/// workspace's own repositories.
pub(super) async fn kept_folders(
    c: &mut PgConnection,
    ws: &str,
    places: &Places,
) -> Result<Vec<PathBuf>, sqlx::Error> {
    let homes = places.homes(ws);
    let mut kept = shared_folders(c, ws, &homes, &places.other_roots).await?;
    kept.extend(repositories(c, ws).await?.into_iter().map(PathBuf::from));
    Ok(whole(kept, &files::both(&homes)))
}

/// The folders the workspace lists as its repositories.
pub(super) async fn repositories(
    c: &mut PgConnection,
    ws: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT root_path FROM workspace_project_repos WHERE workspace_id = $1::uuid
         UNION SELECT root_path FROM workspace_repos WHERE workspace_id = $1::uuid ORDER BY 1",
    )
    .bind(ws)
    .fetch_all(c)
    .await
}

/// `{ kind, label? | count? }` of what the deletion leaves alone.
async fn stays(
    c: &mut PgConnection,
    t: &Target,
    places: &Places,
    tree: &Tree,
) -> Result<Vec<Value>, sqlx::Error> {
    let mut out = Vec::new();
    let global: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM notes WHERE user_id = $1::uuid AND workspace_id IS NULL)
              + (SELECT count(*) FROM tasks WHERE user_id = $1::uuid AND workspace_id IS NULL)
              + (SELECT count(*) FROM memories WHERE user_id = $1::uuid AND workspace_id IS NULL)
              + (SELECT count(*) FROM documents WHERE user_id = $1 AND workspace_id IS NULL)",
    )
    .bind(&t.user_id)
    .fetch_one(&mut *c)
    .await?;
    if global > 0 {
        out.push(json!({ "kind": "global_entries", "count": global }));
    }
    let mut folders = kept_folders(c, &t.id, places).await?;
    folders.extend(tree.repositories.iter().cloned());
    folders.extend(repositories(c, &t.id).await?.into_iter().map(PathBuf::from));
    if places.home_is_shared() {
        out.push(json!({ "kind": "shared_folder", "label": places.home }));
        folders.retain(|f| !f.starts_with(&places.home));
    }
    folders.sort_unstable();
    folders.dedup_by(|inner, outer| inner.starts_with(outer));
    out.extend(
        folders
            .iter()
            .map(|path| json!({ "kind": "repository", "label": path })),
    );
    let scans: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM scan_folders WHERE workspace_id = $1::uuid ORDER BY path",
    )
    .bind(&t.id)
    .fetch_all(&mut *c)
    .await?;
    out.extend(
        scans
            .iter()
            .map(|path| json!({ "kind": "scan_folder", "label": path })),
    );
    if !worktrees(c, &t.id).await?.is_empty() {
        out.push(json!({ "kind": "branches" }));
    }
    out.extend(
        places
            .remote
            .iter()
            .map(|r| json!({ "kind": "remote_files", "label": r.name })),
    );
    let schedules: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM hooks h JOIN sessions s ON s.id = h.session_id
          WHERE s.workspace_id = $1::uuid AND h.workspace_id IS DISTINCT FROM $1::uuid
            AND NOT coalesce(NOT h.is_enabled AND h.trigger_config->'proposal'->>'sessionId' IN
                 (SELECT p.id::text FROM sessions p WHERE p.workspace_id = $1::uuid), false)",
    )
    .bind(&t.id)
    .fetch_one(&mut *c)
    .await?;
    if schedules > 0 {
        out.push(json!({ "kind": "global_schedule", "count": schedules }));
    }
    let (usage, vendor, learned): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM cost_log WHERE workspace_id = $1::uuid
                     OR session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid)),
                EXISTS (SELECT 1 FROM agents a JOIN sessions s ON s.id = a.session_id
                     JOIN model_config m ON a.model IN (m.name, m.model_id)
                     WHERE s.workspace_id = $1::uuid AND m.provider = 'cli'),
                EXISTS (SELECT 1 FROM skill_proposals WHERE user_id = $2::uuid)
                  OR EXISTS (SELECT 1 FROM profiles WHERE user_id::text = $2 AND facts::text NOT IN ('[]', '{}'))",
    )
    .bind(&t.id)
    .bind(&t.user_id)
    .fetch_one(&mut *c)
    .await?;
    if learned {
        out.push(json!({ "kind": "learned" }));
    }
    if usage {
        out.push(json!({ "kind": "usage_history" }));
    }
    out.push(json!({ "kind": "audit_history" }));
    if vendor {
        out.push(json!({ "kind": "vendor_history" }));
    }
    if places.backups {
        out.push(json!({ "kind": "backups" }));
    }
    Ok(out)
}

/// The worktrees agents of the workspace left on disk.
pub(super) async fn worktrees(c: &mut PgConnection, ws: &str) -> Result<Vec<String>, sqlx::Error> {
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT path FROM (
           SELECT i.lane->'worktree'->>'path' AS path FROM plan_items i JOIN pipelines p ON p.id = i.pipeline_id
             JOIN sessions s ON s.id = p.session_id
            WHERE p.workspace_id = $1::uuid OR s.workspace_id = $1::uuid
           UNION ALL
           SELECT n.result->'worktree'->>'worktreePath' FROM swarm_nodes n
            WHERE n.workspace_id = $1::uuid
               OR n.root_session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid)) w
          WHERE path IS NOT NULL ORDER BY path",
    )
    .bind(ws)
    .fetch_all(c)
    .await?;
    Ok(paths)
}

/// The preview of `t`, read in one transaction. `tree` is what the walk of
/// its folders found and `unsaved` those of its worktrees that stay.
pub(super) async fn preview(
    c: &mut PgConnection,
    t: &Target,
    places: &Places,
    tree: &Tree,
    unsaved: &[String],
) -> Result<Preview, Failure> {
    let mut hash = Sha256::new();
    hash.update(format!("{}\n", json!(t.name)));
    let counts = counts(c, &t.id, &places.environments, &mut hash).await?;
    let project: Option<i32> =
        sqlx::query_scalar("SELECT revision FROM workspace_projects WHERE workspace_id = $1::uuid")
            .bind(&t.id)
            .fetch_optional(&mut *c)
            .await?;
    hash.update(format!(
        "project:{project:?}\nfiles:{}:{}\n",
        tree.own, tree.own_bytes
    ));
    let digest = hex(&hash.finalize());
    let mut stays = stays(c, t, places, tree).await?;
    stays.extend(
        unsaved
            .iter()
            .map(|path| json!({ "kind": "worktree", "label": path })),
    );
    let shown: Vec<Value> = counts
        .iter()
        .map(|(kind, count)| json!({ "kind": kind, "count": count }))
        .collect();
    let body = json!({
        "workspaceId": t.id, "name": t.name, "digest": digest, "counts": shown,
        "files": { "count": tree.count, "bytes": tree.bytes, "complete": tree.complete },
        "stays": stays,
    });
    Ok(Preview {
        digest,
        counts,
        body,
    })
}

/// What runs in the workspace, as the owner is told before it is stopped.
pub(super) async fn running(
    state: &crate::AppState,
    c: &mut PgConnection,
    ws: &str,
) -> Result<Value, sqlx::Error> {
    let sessions = sessions(c, ws).await?;
    let (agents, pipelines, jobs, companion): (i64, i64, i64, bool) =
        sqlx::query_as(AssertSqlSafe(format!(
        "SELECT (SELECT count(*) FROM agents WHERE status = 'running' AND (workspace_id = $1::uuid
                    OR session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid))),
                (SELECT count(*) FROM pipelines WHERE status IN ('planning', 'running', 'awaiting_approval')
                    AND (workspace_id = $1::uuid OR session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid))),
                (SELECT count(*) FROM background_jobs WHERE workspace_id = $1::uuid AND status IN ('queued', 'running')),
                {COMPANION_RUNS}"
    )))
    .bind(ws)
    .fetch_one(&mut *c)
    .await?;
    let scans = crate::routes::scan_folders::scanning(c, ws).await?;
    let chats = state.agents.get().map_or(0, |host| {
        let turns = &host.service.turns;
        sessions
            .iter()
            .filter(|s| turns.is_running(s) || turns.queued(s) > 0)
            .count()
    });
    Ok(
        json!({ "chats": chats, "agents": agents, "pipelines": pipelines, "jobs": jobs, "scans": scans, "companion": companion }),
    )
}

/// The chats of the workspace.
pub(super) async fn sessions(c: &mut PgConnection, ws: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id::text FROM sessions WHERE workspace_id = $1::uuid")
        .bind(ws)
        .fetch_all(c)
        .await
}

/// Whether the companion does something in the workspace `$1` right now. A
/// goal that is open does not run by that.
pub(super) const COMPANION_RUNS: &str = "(
    EXISTS (SELECT 1 FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
             WHERE g.workspace_id = $1::uuid AND a.status = 'running' AND a.lease_until > now())
 OR EXISTS (SELECT 1 FROM companion_activations a JOIN companion_goals g ON g.id = a.goal_id
             WHERE g.workspace_id = $1::uuid AND a.status = 'launched')
 OR EXISTS (SELECT 1 FROM companion_wakes w JOIN companion_settings c ON c.id = w.settings_id
             WHERE c.workspace_id = $1::uuid AND w.status = 'running' AND w.lease_until > now()))";

/// The folders on this machine the workspace's chats worked in: what Octipus
/// kept for them is there.
pub(super) async fn worked_folders(
    c: &mut PgConnection,
    ws: &str,
    places: &Places,
) -> Result<Vec<PathBuf>, sqlx::Error> {
    let worked: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT DISTINCT context->>'executionEnvironmentId', context->>'projectPath' FROM sessions
          WHERE workspace_id = $1::uuid AND starts_with(context->>'projectPath', '/')",
    )
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    let mut folders: Vec<PathBuf> = worked
        .into_iter()
        .filter(|(env, folder)| !places.is_remote(env.as_deref(), folder))
        .map(|(_, folder)| folder.into())
        .collect();
    folders.extend(repositories(c, ws).await?.into_iter().map(PathBuf::from));
    folders.extend(places.own_roots.iter().map(PathBuf::from));
    // Where a chat without a project works: the folder itself may stay.
    folders.push(places.home.join("files"));
    folders.sort_unstable();
    folders.dedup();
    Ok(folders)
}

/// The walk of every folder that goes, off the async threads.
pub(super) async fn tree(
    c: &mut PgConnection,
    t: &Target,
    places: &Places,
) -> Result<Tree, Failure> {
    let keep = kept_folders(c, &t.id, places).await?;
    let artifacts: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM artifacts WHERE workspace_id = $1::uuid")
            .bind(&t.id)
            .fetch_all(&mut *c)
            .await?;
    let folders = worked_folders(c, &t.id, places).await?;
    let (places, homes) = (places.clone(), places.homes(&t.id));
    let uploads = tokio::task::spawn_blocking({
        let folders = folders.clone();
        move || folders.iter().any(|f| files::kept_repository(f))
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?;
    // Few keep a repository with their uploads; whose it is takes long.
    let kept: HashSet<String> = if uploads {
        let names = super::purge::kept_files(c, t).await?;
        names.into_iter().collect()
    } else {
        HashSet::new()
    };
    tokio::task::spawn_blocking(move || {
        let mut tree = Tree::default();
        let mut inside = Tree::default();
        for (_, path) in folders.iter().flat_map(|f| files::kept_paths(f, &kept)) {
            files::measure(&path, &[], false, &mut inside);
        }
        tree.repositories = inside.repositories;
        for home in homes {
            files::measure(&home, &keep, home != places.documents, &mut tree);
        }
        for id in artifacts {
            files::measure(&places.bundles.join(id), &[], false, &mut tree);
        }
        tree
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))
}

/// By kind, for comparing and for the audit row.
pub(super) fn map(counts: &[(String, i64)]) -> BTreeMap<&str, i64> {
    counts.iter().map(|(k, n)| (k.as_str(), *n)).collect()
}
