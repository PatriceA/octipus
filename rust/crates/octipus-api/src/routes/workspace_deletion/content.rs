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
        stamped("skills", "skills x WHERE x.workspace_id = $1::uuid", UPDATED),
        arriving(
            "skillProposals",
            "skill_proposals x WHERE x.workspace_id = $1::uuid AND x.status IN ('pending', 'candidate')",
        ),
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
    /// `<rootPath>`.
    pub data: PathBuf,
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

    /// The folders that something of the workspace is below, by each of their
    /// names. While one of them is not there its disk is not either.
    fn roots(&self, documents: &[String]) -> Vec<PathBuf> {
        // A link that leads nowhere says that the disk is away.
        let known = |root: &Path| !files::is_missing(root).unwrap_or(false);
        let below = |root: &Path| {
            let users = Some(root.join(files::USERS)).filter(|p| p.exists());
            users.or_else(|| known(root).then(|| root.to_owned()))
        };
        let mut roots = vec![below(&self.data).unwrap_or_else(|| self.data.clone())];
        roots.extend(below(&self.documents_root).or_else(|| {
            let stored = documents
                .iter()
                .any(|d| Path::new(d).starts_with(&self.documents_root));
            stored.then(|| self.documents_root.clone())
        }));
        roots.extend(known(&self.bundles).then(|| self.bundles.clone()));
        roots.iter().flat_map(|root| files::names(root)).collect()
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
    /// What the removal has to know of it.
    pub work: super::Work,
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
/// A folder has many names, so they are compared with their links resolved.
/// Of a home that is a link nothing behind it is looked for: it stays itself
/// when a path of something else leads through it.
pub(super) async fn shared_folders(
    c: &mut PgConnection,
    ws: &str,
    homes: &[PathBuf],
    other_roots: &[String],
) -> Result<Vec<PathBuf>, sqlx::Error> {
    let links = homes.iter().filter(|h| h.is_symlink());
    let homes = files::both(&files::unlinked(homes));
    // Octipus itself wrote where a document is, and there can be very many.
    let mut found: Vec<PathBuf> = sqlx::query_scalar::<_, String>(
        "SELECT root_path FROM workspace_project_repos WHERE workspace_id <> $1::uuid
           UNION SELECT root_path FROM workspace_repos WHERE workspace_id IS DISTINCT FROM $1::uuid
           UNION SELECT path FROM scan_folders WHERE workspace_id IS DISTINCT FROM $1::uuid
           UNION SELECT context->>'projectPath' FROM sessions
              WHERE workspace_id IS DISTINCT FROM $1::uuid AND context->>'projectPath' IS NOT NULL
           UNION SELECT storage_path FROM documents WHERE workspace_id IS DISTINCT FROM $1::uuid
              AND EXISTS (SELECT 1 FROM unnest($2::text[]) h WHERE storage_path = h OR starts_with(storage_path, h || '/'))",
    )
    .bind(ws)
    .bind(homes.iter().map(|h| h.to_string_lossy()).collect::<Vec<_>>())
    .fetch_all(c)
    .await?
    .into_iter()
    .map(PathBuf::from)
    .collect();
    found.extend(other_roots.iter().map(PathBuf::from));
    let mut shared = whole(&found, &homes);
    let used = |link: &&PathBuf| found.iter().any(|p| files::is_through(link, p));
    shared.extend(links.filter(used).cloned());
    Ok(shared)
}

/// Those of `paths` that are in one of `homes`, by any name, each as the
/// outermost repository around it there, and none twice. The way to one can
/// lead through a link: then that is what stays.
pub(super) fn whole(paths: &[PathBuf], homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = files::both(paths)
        .into_iter()
        .filter_map(|p| {
            let home = homes.iter().find(|h| p.starts_with(h))?;
            let root = p
                .ancestors()
                .take_while(|a| a.starts_with(home))
                .filter(|a| a.is_symlink() || files::is_repository(a).unwrap_or(true))
                .last();
            Some(root.map_or_else(|| p.clone(), Path::to_owned))
        })
        .collect();
    out.sort_unstable();
    // Sorted by component, so what is in a folder follows it.
    out.dedup_by(|inner, outer| inner.starts_with(outer));
    out
}

/// What stays in the folders that go: what something else uses, and whatever
/// the workspace lists as its repositories. Those are not looked at: their
/// disk may be away.
pub(super) async fn kept_folders(
    c: &mut PgConnection,
    ws: &str,
    places: &Places,
) -> Result<Vec<PathBuf>, sqlx::Error> {
    let mut homes = places.homes(ws);
    let worked = worked_folders(c, ws, places).await?;
    homes.extend(worked.iter().flat_map(|f| files::kept_areas(f)));
    let mut kept = shared_folders(c, ws, &homes, &places.other_roots).await?;
    kept.extend(repositories(c, ws).await?.into_iter().map(PathBuf::from));
    Ok(kept)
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
    // One folder by two names.
    let mut told = HashSet::new();
    folders.retain(|f| told.insert(std::fs::canonicalize(f).unwrap_or_else(|_| f.clone())));
    out.extend(
        folders
            .iter()
            .map(|path| json!({ "kind": "repository", "label": path })),
    );
    out.extend(
        tree.linked
            .iter()
            .map(|path| json!({ "kind": "linked_folder", "label": path })),
    );
    out.extend(tree.elsewhere.iter().map(
        |(path, count)| json!({ "kind": "documents_elsewhere", "label": path, "count": count }),
    ));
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
                EXISTS (SELECT 1 FROM skill_proposals
                     WHERE user_id = $2::uuid AND workspace_id IS NULL)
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
/// its folders found, `unsaved` those of its worktrees that stay and `going`
/// the others.
pub(super) async fn preview(
    c: &mut PgConnection,
    t: &Target,
    places: &Places,
    tree: &Tree,
    unsaved: &[PathBuf],
    going: &[PathBuf],
) -> Result<Preview, Failure> {
    let mut hash = Sha256::new();
    hash.update(format!("{}\n", json!(t.name)));
    let mut counts = counts(c, &t.id, &places.environments, &mut hash).await?;
    if !going.is_empty() {
        counts.push((
            "worktrees".into(),
            i64::try_from(going.len()).unwrap_or(i64::MAX),
        ));
    }
    let project: Option<i32> =
        sqlx::query_scalar("SELECT revision FROM workspace_projects WHERE workspace_id = $1::uuid")
            .bind(&t.id)
            .fetch_optional(&mut *c)
            .await?;
    hash.update(format!(
        "project:{project:?}\nfiles:{}:{}\nworktrees:{}\ngoing:{}\n",
        tree.own,
        tree.own_bytes,
        json!(unsaved),
        json!(going)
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
        work: super::Work::default(),
    })
}

/// What runs in the workspace, as the owner is told before it is stopped.
pub(super) async fn running(
    state: &crate::AppState,
    c: &mut PgConnection,
    ws: &str,
) -> Result<Value, sqlx::Error> {
    let sessions = sessions(c, ws).await?;
    // A schedule can work in a chat of another workspace.
    let schedules = schedules(c, ws).await?;
    let starting = starting(c, &schedules).await?;
    let (agents, pipelines, jobs, companion): (i64, i64, i64, bool) =
        sqlx::query_as(AssertSqlSafe(format!(
        "SELECT (SELECT count(*) FROM agents WHERE status = 'running' AND (workspace_id = $1::uuid
                    OR session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid)
                    OR origin->>'hookId' IN (SELECT id::text FROM hooks WHERE workspace_id = $1::uuid))),
                (SELECT count(*) FROM pipelines WHERE status IN ('planning', 'running', 'awaiting_approval')
                    AND (workspace_id = $1::uuid OR session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid)
                      OR EXISTS (SELECT 1 FROM agents a WHERE a.id = root_agent_id
                           AND a.origin->>'hookId' IN (SELECT id::text FROM hooks WHERE workspace_id = $1::uuid)))),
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
        json!({ "chats": chats, "agents": agents + starting, "pipelines": pipelines, "jobs": jobs, "scans": scans, "companion": companion }),
    )
}

/// The schedules of the workspace.
pub(super) async fn schedules(c: &mut PgConnection, ws: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id::text FROM hooks WHERE workspace_id = $1::uuid")
        .bind(ws)
        .fetch_all(c)
        .await
}

/// How many runs of `schedules` have no agent at work: it waits for its chat,
/// is just being started, or the run has none.
pub(super) async fn starting(
    c: &mut PgConnection,
    schedules: &[String],
) -> Result<i64, sqlx::Error> {
    let mut runs = crate::schedule_actions::under_way();
    runs.retain(|hook| schedules.contains(hook));
    if runs.is_empty() {
        return Ok(0);
    }
    sqlx::query_scalar(
        "SELECT count(*) FROM unnest($1::text[]) r WHERE NOT EXISTS
            (SELECT 1 FROM agents WHERE status = 'running' AND origin->>'hookId' = r)",
    )
    .bind(runs)
    .fetch_one(c)
    .await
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
    let homes = places.homes(ws);
    folders.retain(|f| !files::is_behind_link(f, &homes));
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
    let documents: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT x.storage_path FROM documents x WHERE x.workspace_id = $1::uuid AND x.storage_path <> ''
            AND NOT EXISTS (SELECT 1 FROM scan_folders s WHERE s.workspace_id = $1::uuid
                             AND starts_with(x.storage_path, rtrim(s.path, '/') || '/'))",
    )
    .bind(&t.id)
    .fetch_all(&mut *c)
    .await?;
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
        for folder in &folders {
            match files::kept_paths(folder, &kept) {
                Ok(found) => found
                    .iter()
                    .for_each(|(_, path)| files::measure(path, &keep, false, &mut inside)),
                Err(_) => inside.complete = false,
            }
        }
        tree.repositories = inside.repositories;
        tree.complete = inside.complete && places.data.exists();
        for home in &homes {
            files::measure(home, &keep, *home != places.documents, &mut tree);
        }
        tree.linked.sort_unstable();
        tree.linked.dedup();
        tree.roots = places.roots(&documents);
        let bundles: Vec<PathBuf> = artifacts.iter().map(|a| places.bundles.join(a)).collect();
        let away = files::away(&tree.roots);
        tree.there = homes
            .iter()
            .chain(&bundles)
            .cloned()
            .chain(folders.iter().map(|f| f.join(".octipus")))
            .filter(|p| !files::is_missing(p).unwrap_or(false) || files::is_away(&away, p))
            .collect();
        let homes = files::both(&homes);
        for path in documents.iter().map(Path::new) {
            match files::is_elsewhere(&places.documents_root, path) {
                // In a folder that goes it goes too.
                Ok(true) if !homes.iter().any(|h| path.starts_with(h)) => {
                    let folder = path.parent().unwrap_or(path).to_owned();
                    *tree.elsewhere.entry(folder).or_default() += 1;
                }
                Ok(_) => {}
                Err(_) => tree.complete = false,
            }
        }
        tree.kept = keep;
        for bundle in &bundles {
            files::measure(bundle, &[], false, &mut tree);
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
