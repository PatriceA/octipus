//! Full traces on disk: who is traced, the masking, the files under
//! `<root>/trajectories/traces/<day>/`, their space cap and their retention
//! (docs/OBSERVABILITY.md "Full traces"). The capture itself is
//! [`octipus_agent::trajectories::trace`].
//!
//! A turn is traced only when the admin turned `trajectories.fullTrace` on
//! and the owner of the turn's personal workspace opted in
//! (`workspaces.metadata.fullTrace`). Both are read again when a run is
//! stored, so turning either off also stops the runs still going.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, NaiveDate, Utc};
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use octipus_agent::trajectories::trace::{FinishedTrace, TraceHost, TraceScope, TraceTurn};
use octipus_agent::trajectories::{Mask, MaskHost};
use octipus_tools::shell::sandbox::SandboxMode;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::routes::agents_views::MaskOnly;

/// The most one run may take, about the size of its file; a larger one is
/// not written.
const MAX_RUN_BYTES: u64 = 32 * 1024 * 1024;
/// How long the measured use of the workspaces is trusted: another process
/// may write to the same directory. Measuring reads the header of every file,
/// 0.3 s for 10,000 of them (1 s when not cached by the system), too much for
/// every run.
const USAGE_FRESH: Duration = Duration::from_hours(1);
const PARTIAL: &str = ".partial-";

fn dir(root: &Path) -> PathBuf {
    root.join("trajectories").join("traces")
}

struct Settings {
    on: bool,
    cap_mb: i64,
    retention_days: i64,
    sandbox: SandboxMode,
}

impl Settings {
    async fn read(state: &AppState) -> Self {
        let snap = match state.native.as_ref() {
            Some(native) => native.settings().current().await,
            None => None,
        };
        let get = |k: &str| snap.as_ref().and_then(|s| s.service.get(k));
        let at_least_one = |k: &str, default: i64| {
            crate::agent_host::count(get(k))
                .and_then(|n| i64::try_from(n).ok())
                .filter(|n| *n >= 1)
                .unwrap_or(default)
        };
        Self {
            on: get("trajectories.fullTrace").and_then(Value::as_bool) == Some(true),
            cap_mb: at_least_one("trajectories.traceMaxMbPerWorkspace", 512),
            retention_days: at_least_one("trajectories.traceRetentionDays", 30),
            sandbox: SandboxMode::from_setting(
                get("security.shellSandbox").and_then(Value::as_str),
            ),
        }
    }

    fn cap_bytes(&self) -> u64 {
        u64::try_from(self.cap_mb)
            .unwrap_or(0)
            .saturating_mul(1024 * 1024)
    }
}

/// The settings when the turn is to be traced: both opt-ins stand, its
/// workspace is the user's own and not at its cap, and the session exists.
async fn allowed(
    state: &AppState,
    db: &PgPool,
    turn: &TraceTurn,
) -> Result<Option<Settings>, sqlx::Error> {
    let settings = Settings::read(state).await;
    if !settings.on {
        return Ok(None);
    }
    let yes: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM workspaces w JOIN sessions s ON s.id = $4::uuid AND s.user_id = w.user_id
           WHERE w.id = $1::uuid AND w.user_id = $2::uuid AND w.kind = 'personal'
             AND w.archived_at IS NULL AND w.metadata->'fullTrace' = 'true'::jsonb
             AND coalesce((w.metadata->'traceFull'->>'capMb')::bigint < $3, true))",
    )
    .bind(&turn.workspace_id)
    .bind(&turn.user_id)
    .bind(settings.cap_mb)
    .bind(&turn.root_session_id)
    .fetch_one(db)
    .await?;
    Ok(yes.then_some(settings))
}

/// The vault values the turn could have seen; `None` when they could not be
/// read, and then nothing is written.
type Secrets = Option<Arc<MaskOnly>>;

async fn secrets(state: &AppState, turn: &TraceTurn) -> Secrets {
    match MaskOnly::read(state, &turn.user_id, Some(&turn.workspace_id)).await {
        Ok(values) => Some(Arc::new(values)),
        Err(err) => {
            tracing::warn!(
                ?err,
                session_id = turn.root_session_id,
                "Full trace not written: the vault values to mask could not be read"
            );
            None
        }
    }
}

/// The secrets to hide in the compact records of the agent service.
pub(crate) fn mask_host(state: Weak<AppState>) -> MaskHost {
    async fn read(state: Weak<AppState>, user: String, ws: Option<String>) -> Option<MaskOnly> {
        MaskOnly::read(&*state.upgrade()?, &user, ws.as_deref())
            .await
            .inspect_err(|err| {
                tracing::warn!(
                    ?err,
                    user_id = user,
                    "Trajectory recorded without its texts: the vault values to mask could not be read"
                );
            })
            .ok()
    }
    Arc::new(move |user, ws| {
        let before = tokio::spawn(read(state.clone(), user.clone(), ws.clone()));
        let after = read(state.clone(), user, ws);
        Box::pin(async move {
            let (before, after) = (before.await.ok()??, after.await?);
            Some(Arc::new(MaskOnly::mask(&[&before, &after])) as Mask)
        })
    })
}

/// The `with_traces` host of the agent service.
pub(crate) fn host(state: Weak<AppState>, db: PgPool) -> TraceHost {
    Arc::new(move |turn| {
        let (weak, db) = (state.clone(), db.clone());
        Box::pin(async move {
            let state = weak.upgrade()?;
            match allowed(&state, &db, &turn).await {
                Ok(Some(settings)) => {
                    static WARNED: Once = Once::new();
                    if settings.sandbox.runs_unwrapped() {
                        WARNED.call_once(|| tracing::warn!(
                            mode = settings.sandbox.as_str(),
                            "Full traces are written while shell commands run without a sandbox: an agent of any user can read the traces of every user. Set security.shellSandbox to required (bwrap or firejail installed)"
                        ));
                    }
                    // Read now as well as at the end: a secret the turn
                    // replaces or deletes is gone from the vault by then. The
                    // turn does not wait for it.
                    let (s, t) = (Arc::clone(&state), turn.clone());
                    let before = tokio::spawn(async move { secrets(&s, &t).await })
                        .map(Result::ok)
                        .map(Option::flatten)
                        .boxed()
                        .shared();
                    let scope: Arc<dyn TraceScope> = Arc::new(Scope(Arc::new(Rules {
                        state: weak,
                        db,
                        turn,
                        before,
                        limit: settings.cap_bytes().min(MAX_RUN_BYTES),
                        written: Mutex::new(Some(Vec::new())),
                    })));
                    Some(scope)
                }
                Ok(None) => None,
                Err(err) => {
                    tracing::warn!(%err, "Full trace consent could not be read; turn not traced");
                    None
                }
            }
        })
    })
}

struct Rules {
    state: Weak<AppState>,
    db: PgPool,
    turn: TraceTurn,
    before: Shared<BoxFuture<'static, Secrets>>,
    limit: u64,
    /// The turn's files, relative to the root; `None` once it was discarded.
    written: Mutex<Option<Vec<String>>>,
}

struct Scope(Arc<Rules>);

impl TraceScope for Scope {
    fn limit(&self) -> usize {
        usize::try_from(self.0.limit).unwrap_or(usize::MAX)
    }

    fn store(&self, trace: FinishedTrace) -> BoxFuture<'static, Option<String>> {
        let rules = Arc::clone(&self.0);
        Box::pin(async move {
            match rules.store(trace).await {
                Ok(path) => path,
                Err(err) => {
                    tracing::warn!(%err, session_id = rules.turn.root_session_id, "Full trace not written");
                    None
                }
            }
        })
    }

    fn discard(&self) {
        let written = lock(&self.0.written).take().unwrap_or_default();
        let root = self.0.turn.workspace_root.clone();
        tokio::task::spawn_blocking(move || remove_files(&root, &written));
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

impl Rules {
    async fn store(&self, trace: FinishedTrace) -> Result<Option<String>, AnyError> {
        let Some(state) = self.state.upgrade() else {
            return Ok(None);
        };
        let turn = &self.turn;
        let Some(settings) = allowed(&state, &self.db, turn).await? else {
            return Ok(None);
        };
        let cap = settings.cap_bytes();
        if trace.too_large {
            if cap <= self.limit {
                pause(&self.db, turn, settings.cap_mb).await?;
            }
            tracing::warn!(
                session_id = turn.root_session_id,
                agent_id = trace.run.agent_id,
                limit_bytes = self.limit,
                "Full trace not written: the run is too large"
            );
            return Ok(None);
        }
        let (Some(before), Some(after)) = (self.before.clone().await, secrets(&state, turn).await)
        else {
            return Ok(None);
        };
        // A file name part; ids are UUIDs, with or without dashes.
        let name_ok = |id: &str| {
            !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if !name_ok(&turn.root_session_id) || !name_ok(&trace.run.agent_id) {
            return Err("unexpected session or agent id".into());
        }
        let adapter: Option<Value> = sqlx::query_scalar::<_, Option<String>>(
            "SELECT (metadata->'adapter')::text FROM model_config WHERE name = $1",
        )
        .bind(&trace.run.model_name)
        .fetch_optional(&self.db)
        .await?
        .flatten()
        .and_then(|a| serde_json::from_str(&a).ok());
        let node = trace
            .run
            .parent_agent_id
            .is_some()
            .then_some(trace.run.agent_id.as_str());
        let checks = octipus_agent::trajectories::verification(
            &self.db,
            &turn.root_session_id,
            trace.started_at,
            node,
        )
        .await?;
        let job = turn.clone();
        let written = tokio::task::spawn_blocking(move || {
            let secrets = MaskOnly::mask(&[&before, &after]);
            let mask = |s: &str| octipus_memory::pii::filter_pii(&secrets(s)).0;
            let bytes = trace.to_jsonl(
                &job,
                octipus_core::install::version(),
                adapter.as_ref(),
                checks.as_ref(),
                &mask,
            );
            write(&job, &trace.run.agent_id, trace.ended_at, &bytes, cap)
        })
        .await??;
        let Some(path) = written else {
            pause(&self.db, turn, settings.cap_mb).await?;
            return Ok(None);
        };
        // The session or the workspace was deleted, or the turn discarded,
        // while the file was being written: whoever did found nothing.
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1::uuid)
                AND EXISTS (SELECT 1 FROM workspaces WHERE id = $2::uuid)",
        )
        .bind(&turn.root_session_id)
        .bind(&turn.workspace_id)
        .fetch_one(&self.db)
        .await?;
        let kept = owned
            && lock(&self.written)
                .as_mut()
                .map(|w| w.push(path.clone()))
                .is_some();
        if !kept {
            let root = turn.workspace_root.clone();
            tokio::task::spawn_blocking(move || remove_files(&root, &[path])).await?;
            return Ok(None);
        }
        Ok(Some(path))
    }
}

/// The workspace reached its cap: stop tracing it and tell its owner, once.
/// The daily sweep, a higher cap or opting in again lifts it.
async fn pause(db: &PgPool, turn: &TraceTurn, cap_mb: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH w AS (
           UPDATE workspaces SET metadata = metadata || jsonb_build_object('traceFull', jsonb_build_object('capMb', $2::bigint))
           WHERE id = $1::uuid AND kind = 'personal'
             AND coalesce((metadata->'traceFull'->>'capMb')::bigint < $2, true)
           RETURNING id, user_id, name)
         INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         SELECT user_id, id, 'trajectories.trace_cap', 'Full traces paused',
                'The full traces of workspace \"' || name || '\" reached ' || $2::text
                  || ' MB, so new conversations are not traced. Tracing resumes once old traces expire or are deleted.',
                jsonb_build_object('workspaceId', id, 'capMb', $2::bigint)
         FROM w",
    )
    .bind(&turn.workspace_id)
    .bind(cap_mb)
    .execute(db)
    .await?;
    Ok(())
}

// ── Files ──────────────────────────────────────────────────────────────────

/// What the workspaces use in a traces directory, by workspace id.
struct Usage {
    at: Instant,
    bytes: HashMap<String, u64>,
}

/// Held by whoever changes the files, so a compression cannot bring back a
/// file a session delete just removed. Usage by traces directory.
// ponytail: one lock per process, not per directory (there is one). Another
// process is covered by the daily sweep, which drops the traces of deleted
// sessions and workspaces.
static FILES: Mutex<Option<HashMap<PathBuf, Usage>>> = Mutex::new(None);

type Held = std::sync::MutexGuard<'static, Option<HashMap<PathBuf, Usage>>>;

fn hold() -> Held {
    lock(&FILES)
}

/// What `result` holds. One unreadable or stray entry must not stop the work
/// on the others: it is logged and passed over.
fn or_skip<T>(path: &Path, result: std::io::Result<T>) -> Option<T> {
    result
        .inspect_err(|err| tracing::warn!(%err, path = %path.display(), "Full trace entry skipped"))
        .ok()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let read = match std::fs::read_dir(dir) {
        // Nothing was traced yet, or the day just went.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        r => or_skip(dir, r),
    };
    read.into_iter()
        .flatten()
        .filter_map(|e| or_skip(dir, e))
        .map(|e| e.path())
        .collect()
}

/// The day directories.
fn days(traces: &Path) -> Vec<(NaiveDate, PathBuf)> {
    entries(traces)
        .into_iter()
        .filter_map(|p| Some((NaiveDate::parse_from_str(name(&p), "%Y-%m-%d").ok()?, p)))
        .collect()
}

fn name(path: &Path) -> &str {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e == ext)
}

fn session_of(path: &Path) -> &str {
    name(path).split('.').next().unwrap_or_default()
}

/// The workspace a trace belongs to, from its header.
fn workspace_of(path: &Path) -> std::io::Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    let raw: Box<dyn std::io::Read> = if has_extension(path, "gz") {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut line = String::new();
    std::io::BufReader::new(raw.take(64 * 1024)).read_line(&mut line)?;
    Ok(serde_json::from_str::<Value>(&line)
        .ok()
        .and_then(|h| h.get("workspaceId")?.as_str().map(str::to_owned)))
}

fn measure(traces: &Path) -> Usage {
    let mut bytes = HashMap::new();
    for path in days(traces).iter().flat_map(|(_, day)| entries(day)) {
        // One that cannot be read goes uncounted.
        if let (Ok(meta), Ok(Some(ws))) = (std::fs::metadata(&path), workspace_of(&path)) {
            *bytes.entry(ws).or_insert(0) += meta.len();
        }
    }
    Usage {
        at: Instant::now(),
        bytes,
    }
}

/// Write a masked trace; its path relative to the workspace root, or `None`
/// when the workspace has no room for it. The file appears under its name
/// only once complete.
fn write(
    turn: &TraceTurn,
    agent: &str,
    ended_at: DateTime<Utc>,
    bytes: &[u8],
    cap: u64,
) -> std::io::Result<Option<String>> {
    let traces = dir(&turn.workspace_root);
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut held = hold();
    let all = held.get_or_insert_with(HashMap::new);
    let used = |u: &Usage| u.bytes.get(&turn.workspace_id).copied().unwrap_or(0);
    // Measured again before the workspace is called full: files another
    // process removed still count in the kept numbers.
    let fits = |u: &Usage| used(u).saturating_add(size) <= cap;
    let known = all
        .get(&traces)
        .is_some_and(|u| u.at.elapsed() < USAGE_FRESH && fits(u));
    if !known {
        all.insert(traces.clone(), measure(&traces));
    }
    let Some(usage) = all.get_mut(&traces).filter(|u| fits(u)) else {
        return Ok(None);
    };
    let day = ended_at.format("%Y-%m-%d").to_string();
    std::fs::create_dir_all(turn.workspace_root.join("trajectories"))?;
    create_private_dir(&traces.join(&day))?;
    let stem = format!("{}.{agent}", turn.root_session_id);
    let taken = |file: &str| {
        let path = traces.join(&day).join(file);
        path.exists() || gz(&path).exists()
    };
    let (mut file, mut n) = (format!("{stem}.jsonl"), 0);
    while taken(&file) {
        n += 1;
        file = format!("{stem}.{n}.jsonl");
    }
    write_private(&traces.join(&day).join(&file), bytes)?;
    *usage.bytes.entry(turn.workspace_id.clone()).or_insert(0) += size;
    Ok(Some(format!("trajectories/traces/{day}/{file}")))
}

fn gz(path: &Path) -> PathBuf {
    let mut name = path.to_path_buf().into_os_string();
    name.push(".gz");
    name.into()
}

/// Traces hold whole conversations: only the server's user may read them.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(path)
}

/// Write `path` under another name first, so a crash leaves no half file
/// that looks complete.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = path.with_file_name(format!("{PARTIAL}{}", uuid::Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let done = opts
        .open(&partial)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&partial, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    done
}

/// Remove the files `which` picks; how many went.
fn remove(root: &Path, which: impl Fn(&Path) -> bool) -> usize {
    let traces = dir(root);
    let mut held = hold();
    let mut removed = 0;
    for (_, day) in days(&traces) {
        let before = removed;
        for path in entries(&day).iter().filter(|p| which(p)) {
            removed += usize::from(or_skip(path, std::fs::remove_file(path)).is_some());
        }
        if removed > before {
            // Goes only when empty.
            let _ = std::fs::remove_dir(&day);
        }
    }
    if removed > 0
        && let Some(all) = held.as_mut()
    {
        all.remove(&traces);
    }
    removed
}

fn remove_sessions(root: &Path, sessions: &HashSet<String>) -> usize {
    remove(root, |p| sessions.contains(session_of(p)))
}

fn remove_workspaces(root: &Path, workspaces: &HashSet<String>) -> usize {
    remove(
        root,
        |p| matches!(workspace_of(p), Ok(Some(ws)) if workspaces.contains(&ws)),
    )
}

/// `files` are paths as [`write()`] returns them; one may be gzipped by now.
fn remove_files(root: &Path, files: &[String]) -> usize {
    let files: Vec<PathBuf> = files.iter().map(|f| root.join(f)).collect();
    remove(root, |p| files.iter().any(|f| p == f || p == gz(f)))
}

/// Delete the traces of a deleted session. What could not be removed is
/// logged; the daily sweep tries again.
pub(crate) async fn session_deleted(state: &AppState, session: &str) {
    owner_deleted(state, session, remove_sessions).await;
}

/// [`session_deleted`] for a deleted workspace and its sessions.
pub(crate) async fn workspace_deleted(state: &AppState, workspace: &str, sessions: &[String]) {
    owner_deleted(state, workspace, remove_workspaces).await;
    let root = root(state).await;
    let ids: HashSet<String> = sessions.iter().map(|s| s.to_lowercase()).collect();
    if let Err(err) = tokio::task::spawn_blocking(move || remove_sessions(&root, &ids)).await {
        tracing::error!(%err, workspace, "Traces of a deleted workspace not removed yet");
    }
}

async fn owner_deleted(state: &AppState, id: &str, remove: fn(&Path, &HashSet<String>) -> usize) {
    let root = root(state).await;
    let ids = HashSet::from([id.to_lowercase()]);
    if let Err(err) = tokio::task::spawn_blocking(move || remove(&root, &ids)).await {
        tracing::error!(%err, id, "Traces of a deleted session or workspace not removed yet");
    }
}

async fn root(state: &AppState) -> PathBuf {
    crate::agent_host::install_root(&crate::agent_host::AgentSettings::read(state).await.root)
}

/// Which of `ids` are not in `table`; one that is no UUID is left alone.
async fn missing(
    db: &PgPool,
    table: &'static str,
    ids: impl IntoIterator<Item = String>,
) -> Result<HashSet<String>, sqlx::Error> {
    let ids: Vec<String> = ids
        .into_iter()
        .filter(|s| crate::pipeline::workspace::is_uuid(s))
        .collect();
    let gone: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM unnest($1::text[]) AS t(id)
         WHERE NOT EXISTS (SELECT 1 FROM {table} x WHERE x.id = t.id::uuid)"
    )))
    .bind(&ids)
    .fetch_all(db)
    .await?;
    Ok(gone.into_iter().collect())
}

/// The daily pass over the traces: remove the days past the retention and
/// what a crash left, gzip the finished days, remove the traces of deleted
/// sessions and workspaces, and let workspaces with room again be traced.
///
/// # Errors
/// The database error.
pub(crate) async fn sweep(state: &AppState, now: DateTime<Utc>) -> Result<(), AnyError> {
    let db = state.db().map_err(|e| format!("{e:?}"))?;
    let settings = Settings::read(state).await;
    let (root, days) = (root(state).await, settings.retention_days);
    let r = root.clone();
    let sessions = tokio::task::spawn_blocking(move || tidy(&r, now.date_naive(), days)).await?;
    let gone = missing(db, "sessions", sessions).await?;
    let (r, traces) = (root.clone(), dir(&root));
    let mut used = tokio::task::spawn_blocking(move || {
        remove_sessions(&r, &gone);
        measure(&traces).bytes
    })
    .await?;
    let gone = missing(db, "workspaces", used.keys().cloned()).await?;
    used.retain(|ws, _| !gone.contains(ws));
    if !gone.is_empty() {
        tokio::task::spawn_blocking(move || remove_workspaces(&root, &gone)).await?;
    }
    // A tenth free, so a full workspace is not resumed and paused every day.
    let full: Vec<String> = used
        .into_iter()
        .filter(|(_, n)| *n > settings.cap_bytes() / 10 * 9)
        .map(|(ws, _)| ws)
        .collect();
    sqlx::query(
        "UPDATE workspaces SET metadata = metadata - 'traceFull'
         WHERE metadata ? 'traceFull' AND NOT id::text = ANY($1)",
    )
    .bind(&full)
    .execute(db)
    .await?;
    Ok(())
}

/// Returns the sessions that still have traces.
fn tidy(root: &Path, today: NaiveDate, keep_days: i64) -> HashSet<String> {
    let _held = hold();
    let oldest = chrono::Duration::try_days(keep_days).and_then(|d| today.checked_sub_signed(d));
    let mut sessions = HashSet::new();
    for (date, day) in days(&dir(root)) {
        if oldest.is_some_and(|o| date < o) {
            or_skip(&day, std::fs::remove_dir_all(&day));
            continue;
        }
        for path in entries(&day) {
            if name(&path).starts_with(PARTIAL) {
                or_skip(&path, remove_stale(&path));
                continue;
            }
            sessions.insert(session_of(&path).to_owned());
            if date < today && has_extension(&path, "jsonl") {
                or_skip(&path, compress(&path));
            }
        }
        if date < today {
            // Goes only when empty.
            let _ = std::fs::remove_dir(&day);
        }
    }
    sessions
}

/// Remove what a crash left; a younger file may still be being written.
fn remove_stale(partial: &Path) -> std::io::Result<()> {
    let age = SystemTime::now().duration_since(std::fs::metadata(partial)?.modified()?);
    if age.is_ok_and(|age| age > USAGE_FRESH) {
        std::fs::remove_file(partial)?;
    }
    Ok(())
}

fn compress(path: &Path) -> std::io::Result<()> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&std::fs::read(path)?)?;
    write_private(&gz(path), &enc.finish()?)?;
    std::fs::remove_file(path)
}

#[cfg(test)]
#[path = "trace_store_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(root: &Path) -> TraceTurn {
        TraceTurn {
            root_session_id: "s1".into(),
            user_id: "u".into(),
            workspace_id: "w".into(),
            channel: None,
            workspace_root: root.to_path_buf(),
        }
    }

    fn body(filler: usize) -> Vec<u8> {
        format!("{{\"workspaceId\":\"w\"}}\n{}\n", "x".repeat(filler)).into_bytes()
    }

    #[test]
    fn a_second_run_of_an_agent_gets_its_own_file_and_the_cap_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (turn, at) = (turn(dir.path()), Utc::now());
        let day = at.format("%Y-%m-%d");
        let put = |filler, cap| write(&turn, "a1", at, &body(filler), cap).unwrap();
        assert_eq!(
            put(10, 1000).unwrap(),
            format!("trajectories/traces/{day}/s1.a1.jsonl")
        );
        assert_eq!(
            put(10, 1000).unwrap(),
            format!("trajectories/traces/{day}/s1.a1.1.jsonl")
        );
        assert_eq!(put(1000, 1000), None);
        let names = || {
            let mut n: Vec<String> = entries(&super::dir(dir.path()).join(day.to_string()))
                .iter()
                .map(|p| name(p).to_owned())
                .collect();
            n.sort();
            n
        };
        assert_eq!(names(), ["s1.a1.1.jsonl", "s1.a1.jsonl"]);
        // Another process freed the space: found out before giving up.
        for f in names() {
            std::fs::remove_file(super::dir(dir.path()).join(day.to_string()).join(f)).unwrap();
        }
        assert!(put(900, 1000).is_some());
    }

    #[test]
    fn tidy_compresses_finished_days_and_drops_what_a_crash_left() {
        let dir = tempfile::tempdir().unwrap();
        let (turn, now) = (turn(dir.path()), Utc::now());
        for days in [0, 1, 6] {
            let at = now - chrono::Duration::days(days);
            write(&turn, "a", at, &body(10), 1 << 20).unwrap();
        }
        let day = |days| {
            let at = now - chrono::Duration::days(days);
            super::dir(dir.path()).join(at.format("%Y-%m-%d").to_string())
        };
        let (stale, fresh) = (day(1).join(".partial-1"), day(0).join(".partial-2"));
        std::fs::write(&stale, "half").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_hours(2))
            .unwrap();
        std::fs::write(&fresh, "half").unwrap();
        // Strays that cannot be read as what their name says stop nothing.
        let traces = super::dir(dir.path());
        std::fs::write(traces.join("2000-01-01"), "no directory").unwrap();
        std::fs::write(traces.join("notes.txt"), "stray").unwrap();
        std::fs::create_dir(day(1).join("0.jsonl")).unwrap();
        std::fs::create_dir(day(1).join(".partial-3")).unwrap();
        let sessions = tidy(dir.path(), now.date_naive(), 5);
        assert_eq!(sessions, HashSet::from(["s1".to_owned(), "0".to_owned()]));
        assert!(!day(6).exists() && !stale.exists() && fresh.exists());
        assert!(day(0).join("s1.a.jsonl").exists());
        let zipped = day(1).join("s1.a.jsonl.gz");
        assert!(!day(1).join("s1.a.jsonl").exists());
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&zipped).unwrap())
            .read_to_end(&mut text)
            .unwrap();
        assert_eq!(text, body(10));
        assert_eq!(workspace_of(&zipped).unwrap().as_deref(), Some("w"));
        // A run of the same agent stored under that day later does not hide it.
        let late = write(
            &turn,
            "a",
            now - chrono::Duration::days(1),
            &body(1),
            1 << 20,
        );
        assert!(late.unwrap().unwrap().ends_with("s1.a.1.jsonl"));
        assert_eq!(remove_sessions(dir.path(), &HashSet::from(["s".into()])), 0);
        assert_eq!(
            remove_sessions(dir.path(), &HashSet::from(["s1".into()])),
            3
        );
    }
}
