//! Trajectory recorder (src/core/trajectories/recorder.ts): one root turn is
//! written as one JSONL line under `<workspace>/trajectories/YYYY-MM-DD.jsonl`
//! plus a pointer row in `trajectory_runs`.
//!
//! Like Node, recording never fails the turn: every write error is logged and
//! swallowed. `TRAJECTORY_LOGGING=false` (or `0`/`no`/`off`), or a session
//! whose text stays in its own rows (`contentStorageOff`), records nothing.
//!
//! The record lists the turn's model and tool calls ([`TurnLog`]) without any
//! message content; the content is in a full trace ([`trace`]), which needs
//! an admin's and the workspace owner's consent.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::future::BoxFuture;
use octipus_models::{ClassifiedError, Completion, Request};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::classifier::Classification;
use crate::tool_errors::ErrorClass;

pub mod blank;
pub mod trace;

use trace::{Capture, RunInfo, TraceHost, TraceRun, TraceScope, TraceTurn};

/// `isTrajectoryLoggingDisabled`.
#[must_use]
pub fn logging_disabled() -> bool {
    disabled_by(std::env::var("TRAJECTORY_LOGGING").ok().as_deref())
}

fn disabled_by(v: Option<&str>) -> bool {
    v.is_some_and(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        )
    })
}

/// `trajectoryFilePathForDate`: `<root>/trajectories/YYYY-MM-DD.jsonl` (UTC).
#[must_use]
pub fn file_path_for(date: DateTime<Utc>, root: &Path) -> PathBuf {
    root.join("trajectories")
        .join(format!("{}.jsonl", date.format("%Y-%m-%d")))
}

/// `TrajectoryOutcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failure,
    /// Stopped. The compact record has always called this a failure.
    Cancelled,
}

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
        }
    }

    fn compact(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure | Self::Cancelled => "failure",
        }
    }
}

#[derive(Debug, Default)]
struct Steps {
    list: Vec<Value>,
    total_tokens: u64,
    models: Vec<String>,
}

/// What one root turn did: its model and tool calls and those of its child
/// agents, and whether the turn's runs are traced in full. Reached through
/// the running agent's handle
/// ([`crate::agent_manager::AgentHandle::turn_log`]), so a child joins its
/// parent's.
#[derive(Default)]
pub struct TurnLog {
    steps: Mutex<Steps>,
    trace: Option<Arc<dyn TraceScope>>,
}

impl std::fmt::Debug for TurnLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnLog")
            .field("steps", &self.steps)
            .field("traced", &self.trace.is_some())
            .finish()
    }
}

impl TurnLog {
    #[must_use]
    pub fn new(trace: Option<Arc<dyn TraceScope>>) -> Self {
        Self {
            trace,
            ..Self::default()
        }
    }

    /// The full trace of one of the turn's agents, when the turn is traced.
    /// A vendor CLI runs its own loop, which nothing here sees.
    #[must_use]
    pub fn open_trace(&self, run: RunInfo) -> Option<TraceRun> {
        let scope = self.trace.as_ref().filter(|_| run.provider != "cli")?;
        Some(TraceRun::new(Arc::clone(scope), run))
    }

    fn push(&self, step: Value, tokens: u64, model: Option<&str>) {
        let mut s = self.steps.lock().unwrap_or_else(PoisonError::into_inner);
        s.list.push(step);
        s.total_tokens += tokens;
        if let Some(m) = model.filter(|m| !s.models.iter().any(|k| k == m)) {
            s.models.push(m.to_owned());
        }
    }

    /// A finished model call. Tokens are the provider's; one that reports
    /// none leaves them out.
    fn llm_call(
        &self,
        provider: Option<&str>,
        requested: &str,
        out: &Result<Completion, ClassifiedError>,
        took: Duration,
    ) {
        let model = out
            .as_ref()
            .ok()
            .map(|c| c.model.as_str())
            .filter(|m| !m.is_empty())
            .unwrap_or(requested);
        let mut step = json!({
            "timestamp": iso(Utc::now()), "kind": "llm_call", "model": model,
        });
        let mut tokens = 0;
        if let Ok(c) = out {
            let u = &c.usage;
            tokens = u.total_tokens;
            if u.available || u.total_tokens > 0 {
                step["tokensIn"] = json!(u.input_tokens);
                step["tokensOut"] = json!(u.output_tokens);
                // `None`: the provider did not report cache reads, which is
                // not the same as none.
                step["cachedTokens"] = json!(u.cache_read_tokens);
                step["cacheWriteTokens"] = json!(u.cache_creation_tokens);
                step["reasoningTokens"] = json!(u.reasoning_tokens);
            }
            step["servedBy"] = json!(u.served_by);
            step["costUsd"] = json!(u.reported_cost);
            step["requestId"] = json!(c.request_id.as_deref().and_then(plain_id));
        }
        step["provider"] = json!(provider);
        // ponytail: the loop reads whole answers, so neither is known; a
        // streaming loop would fill both.
        step["timeToFirstTokenMs"] = Value::Null;
        step["generationMs"] = Value::Null;
        step["durationMs"] = json!(millis(took));
        step["outcome"] = json!(if out.is_ok() { "ok" } else { "error" });
        self.push(step, tokens, Some(model));
    }

    fn tool_call(&self, call: &ToolStep<'_>) {
        let mut step =
            json!({"timestamp": iso(Utc::now()), "kind": "tool_call", "tool": call.name});
        step["operationId"] = json!(call.id.and_then(plain_id));
        if let Some((index, size)) = call.batch {
            step["batchIndex"] = json!(index);
            step["batchSize"] = json!(size);
        }
        if let Some(took) = call.took {
            step["durationMs"] = json!(millis(took));
        }
        step["outcome"] = json!(if call.error.is_none() { "ok" } else { "error" });
        if let Some(class) = call.error {
            step["errorClass"] = json!(class.as_str());
        }
        self.push(step, 0, None);
    }

    /// A tool call that a codemode script made. The script itself is a
    /// `tool_call`; its calls are a kind of their own, so counts of tool
    /// calls stay what they were.
    pub fn script_call(&self, id: &str, name: &str, error: Option<&str>, took: Duration) {
        let mut step = json!({
            "timestamp": iso(Utc::now()), "kind": "script_call", "tool": name,
            "operationId": plain_id(id), "durationMs": millis(took),
            "outcome": if error.is_none() { "ok" } else { "error" },
        });
        if let Some(e) = error {
            step["errorClass"] = json!(ErrorClass::of(e).as_str());
        }
        self.push(step, 0, None);
    }

    /// Where the time of one tool lookup went. What its `tool_call` took
    /// beyond these parts was spent before the lookup began: permissions,
    /// hooks and waiting.
    pub fn tool_lookup(&self, registry: Duration, ranking: Duration, serialization: Duration) {
        self.push(
            json!({
                "timestamp": iso(Utc::now()), "kind": "tool_lookup",
                "registryMs": millis(registry), "rankingMs": millis(ranking),
                "serializationMs": millis(serialization),
            }),
            0,
            None,
        );
    }
}

/// One finished tool call of an agent's loop, without its content.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ToolStep<'a> {
    pub name: &'a str,
    /// The call's id, unless the model made the tool up.
    pub id: Option<&'a str>,
    /// Its place in the model's batch and the batch's size.
    pub batch: Option<(usize, usize)>,
    pub error: Option<ErrorClass>,
    /// `None` for a call that never ran.
    pub took: Option<Duration>,
}

/// `id` when it looks like one. Providers choose these, and a record holds no
/// content.
fn plain_id(id: &str) -> Option<&str> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':');
    (!id.is_empty() && id.len() <= 128 && id.bytes().all(ok)).then_some(id)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What one agent's loop reports to: the turn's log and, when the turn is
/// traced, its own trace.
// ponytail: a call cut off by a stop is in neither the steps nor (as a reply)
// the trace, and a CLI agent's own tool calls are not seen at all.
#[derive(Debug, Clone)]
pub struct RunLog {
    turn: Arc<TurnLog>,
    trace: Option<Arc<Capture>>,
    provider: Option<String>,
}

impl RunLog {
    #[must_use]
    pub fn new(turn: Arc<TurnLog>, trace: Option<&TraceRun>) -> Self {
        Self {
            turn,
            trace: trace.map(TraceRun::capture),
            provider: None,
        }
    }

    /// Name the provider of the agent's model in its calls.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub(crate) fn request(&self, r: &Request) {
        if let Some(t) = &self.trace {
            t.request(r);
        }
    }

    pub(crate) fn answer(
        &self,
        requested: &str,
        out: &Result<Completion, ClassifiedError>,
        took: Duration,
    ) {
        self.turn
            .llm_call(self.provider.as_deref(), requested, out, took);
        if let Some(t) = &self.trace {
            t.answer(out, millis(took));
        }
    }

    /// A model call the conversation does not hold (a compaction summary).
    pub(crate) fn side_call(
        &self,
        requested: &str,
        out: &Result<Completion, ClassifiedError>,
        took: Duration,
    ) {
        self.turn
            .llm_call(self.provider.as_deref(), requested, out, took);
    }

    pub(crate) fn tool_call(&self, call: &ToolStep<'_>) {
        self.turn.tool_call(call);
    }
}

/// The checks recorded for `session` since `since` (`verification_evidence`),
/// a child's own when `node` is given; `None` when there are none.
///
/// # Errors
/// The database error.
pub async fn verification(
    db: &PgPool,
    session: &str,
    since: DateTime<Utc>,
    node: Option<&str>,
) -> Result<Option<Value>, sqlx::Error> {
    let (checks, passed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE passed) FROM verification_evidence
         WHERE session_id = $1::uuid AND created_at >= $2::timestamptz
           AND ($3::text IS NULL OR node_id = $3)",
    )
    .bind(session)
    .bind(iso(since))
    .bind(node)
    .fetch_one(db)
    .await?;
    Ok(
        (checks > 0)
            .then(|| json!({"checks": checks, "passed": passed, "failed": checks - passed})),
    )
}

/// What one root turn is recorded with (`TrajectoryRecorderOptions`).
#[derive(Debug, Clone)]
pub struct RecorderOptions {
    pub root_session_id: String,
    pub user_id: String,
    pub user_message: String,
    pub channel: Option<String>,
    /// The turn's workspace, stored on the pointer row.
    pub workspace_id: Option<String>,
    /// The install's workspace root (`workspace.rootPath`, absolute).
    pub workspace_root: PathBuf,
    /// The session's text stays in its own rows: nothing is recorded.
    pub content_storage_off: bool,
}

/// Hides in a text the secrets a turn could have seen.
pub type Mask = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Reads the secrets that a user (an id) could see in a workspace (an id):
/// once when called, as a turn may replace or delete one, and again when the
/// future is awaited, for those it added. `None`: they could not be read, and
/// then the record has no texts.
pub type MaskHost =
    Arc<dyn Fn(String, Option<String>) -> BoxFuture<'static, Option<Mask>> + Send + Sync>;

/// The secrets of one turn.
struct Secrets {
    host: MaskHost,
    /// Read for the first time when the root agent started.
    begun: Option<BoxFuture<'static, Option<Mask>>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("begun", &self.begun.is_some())
            .finish_non_exhaustive()
    }
}

/// Observer of one root turn: create it when the turn starts, call
/// [`TrajectoryRecorder::finalize`] once.
#[derive(Debug)]
pub struct TrajectoryRecorder {
    opts: RecorderOptions,
    started_at: DateTime<Utc>,
    classification: Value,
    prompt_tier: Option<&'static str>,
    disabled: bool,
    log: Arc<TurnLog>,
    /// The root agent's full trace, once it runs.
    trace: Option<TraceRun>,
    secrets: Secrets,
}

/// `toClassification`.
fn to_classification(c: Option<&Classification>) -> Value {
    let Some(c) = c else {
        return json!({"confidence": 0});
    };
    let mut m = Map::new();
    if let Some(t) = c.topic {
        m.insert("topic".into(), json!(t));
    }
    m.insert("confidence".into(), json!(c.confidence));
    m.insert("type".into(), json!(c.kind));
    if let Some(x) = c.complexity {
        m.insert("complexity".into(), json!(x));
    }
    Value::Object(m)
}

/// `redactForWrite`: the PII sweep and whether it changed anything.
fn redact(text: &str) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    let (filtered, types) = octipus_memory::pii::filter_pii(text);
    (filtered, !types.is_empty())
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl TrajectoryRecorder {
    #[must_use]
    pub fn new(opts: RecorderOptions, mask: MaskHost) -> Self {
        Self {
            disabled: logging_disabled() || opts.content_storage_off,
            opts,
            started_at: Utc::now(),
            classification: to_classification(None),
            prompt_tier: None,
            log: Arc::default(),
            trace: None,
            secrets: Secrets {
                host: mask,
                begun: None,
            },
        }
    }

    fn read_secrets(&self) -> BoxFuture<'static, Option<Mask>> {
        (self.secrets.host)(self.opts.user_id.clone(), self.opts.workspace_id.clone())
    }

    /// Ask `host` whether the turn is traced. Never for a recorder that
    /// writes nothing or a turn without a workspace.
    pub async fn admit(&mut self, host: &TraceHost) {
        let Some(workspace_id) = self.opts.workspace_id.clone().filter(|_| !self.disabled) else {
            return;
        };
        let scope = host(TraceTurn {
            root_session_id: self.opts.root_session_id.clone(),
            user_id: self.opts.user_id.clone(),
            workspace_id,
            channel: self.opts.channel.clone(),
            workspace_root: self.opts.workspace_root.clone(),
        })
        .await;
        if scope.is_some() {
            self.log = Arc::new(TurnLog::new(scope));
        }
    }

    /// The log the root agent `run` reports to, its trace opened when the
    /// turn is traced; `None` when the recorder writes nothing.
    pub fn start_root(&mut self, run: RunInfo) -> Option<(Arc<TurnLog>, RunLog)> {
        if self.disabled {
            return None;
        }
        self.secrets.begun = Some(self.read_secrets());
        let provider = run.provider.clone();
        self.trace = self.log.open_trace(run);
        let log = Arc::clone(&self.log);
        let run_log = RunLog::new(Arc::clone(&log), self.trace.as_ref()).with_provider(provider);
        Some((log, run_log))
    }

    /// The turn left nothing to record; its child agents' traces go too.
    pub fn discard(self) {
        if let Some(trace) = self.trace {
            trace.discard();
        }
        if let Some(scope) = &self.log.trace {
            scope.discard();
        }
    }

    /// The recorder writes nothing.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// The prompt tier the root agent runs with.
    pub fn set_prompt_tier(&mut self, lite: bool) {
        self.prompt_tier = Some(if lite { "lite" } else { "full" });
    }

    /// `setClassification`: last write wins.
    pub fn set_classification(&mut self, c: &Classification) {
        self.classification = to_classification(Some(c));
    }

    /// The JSONL record (`TrajectoryRecord`) for an end at `ended_at`.
    fn record(
        &self,
        ended_at: DateTime<Utc>,
        final_response: &str,
        outcome: Outcome,
        failure_reason: Option<&str>,
        mask: Option<&Mask>,
    ) -> Value {
        let hide = |text: &str| mask.map(|m| m(text)).unwrap_or_default();
        // The secrets first: the PII filter could change a part of one.
        let (user, user_red) = redact(&hide(&self.opts.user_message));
        let (resp, resp_red) = redact(&hide(final_response));
        let mut r = json!({
            "schemaVersion": 1,
            "rootSessionId": self.opts.root_session_id,
            "userId": self.opts.user_id,
            "startedAt": iso(self.started_at),
            "endedAt": iso(ended_at),
            "userMessage": user,
            "classification": self.classification,
            "runtime": {
                "version": env!("CARGO_PKG_VERSION"),
                // `null` unless the build named itself: two builds can share
                // a version.
                "build": option_env!("OCTIPUS_BUILD"),
                "promptTier": self.prompt_tier,
                "variants": crate::Variants::active().names(),
                "upstreamOnly": octipus_models::openrouter_only(),
            },
            "steps": [],
            "finalResponse": resp,
            "outcome": outcome.compact(),
        });
        let steps = std::mem::take(
            &mut *self
                .log
                .steps
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        r["steps"] = steps.list.into();
        // JSON.stringify drops `undefined` members.
        if let Some(f) = failure_reason {
            r["failureReason"] = json!(hide(f));
        }
        if mask.is_none() {
            r["contentOmitted"] = json!(true);
        }
        r["totalTokens"] = json!(steps.total_tokens);
        r["modelsUsed"] = json!(steps.models);
        r["expertsUsed"] = json!([]);
        r["piiRedacted"] = json!(user_red || resp_red);
        if let Some(c) = &self.opts.channel {
            r["channel"] = json!(c);
        }
        r
    }

    /// `finalize`: store the full trace, append the JSONL line and insert the
    /// pointer row. Returns the record, or `None` when the recorder is
    /// disabled.
    pub async fn finalize(
        mut self,
        db: &PgPool,
        final_response: &str,
        outcome: Outcome,
        failure_reason: Option<&str>,
    ) -> Option<Value> {
        if self.disabled {
            return None;
        }
        let ended_at = Utc::now();
        let checks = verification(db, &self.opts.root_session_id, self.started_at, None)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "verification read for the trajectory failed");
                None
            });
        let trace = match self.trace.take() {
            Some(mut t) => {
                t.settle(outcome, final_response);
                t.store().await
            }
            None => None,
        };
        let secrets = match self.secrets.begun.take() {
            Some(begun) => begun,
            None => self.read_secrets(),
        };
        let mask = secrets.await;
        let mut record = self.record(
            ended_at,
            final_response,
            outcome,
            failure_reason,
            mask.as_ref(),
        );
        if let Some(v) = checks {
            record["verification"] = v;
        }
        if let Some(path) = trace {
            record["trace"] = json!(path);
        }
        let tokens = record["totalTokens"].as_u64().unwrap_or(0);
        let root = self.opts.workspace_root.clone();
        // The append takes a lock and reads the file; not on a worker thread.
        let written = tokio::task::spawn_blocking(move || {
            let written = write_jsonl_line(&record, &root, ended_at);
            (record, written)
        })
        .await;
        let (record, path, line) = match written {
            Ok((record, Ok((path, line)))) => (record, path, line),
            Ok((record, Err(err))) => {
                tracing::error!(%err, "Trajectory JSONL write failed");
                return Some(record);
            }
            Err(err) => {
                tracing::error!(%err, "Trajectory JSONL write failed");
                return None;
            }
        };
        let inserted = sqlx::query(
            "INSERT INTO trajectory_runs (user_id, workspace_id, root_session_id, outcome, started_at, ended_at, total_tokens, jsonl_path, jsonl_line)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4::trajectory_outcome, $5::timestamptz, $6::timestamptz, $7, $8, $9)",
        )
        .bind(&self.opts.user_id)
        .bind(self.opts.workspace_id.as_deref())
        .bind(&self.opts.root_session_id)
        .bind(outcome.compact())
        .bind(iso(self.started_at))
        .bind(iso(ended_at))
        .bind(i32::try_from(tokens).unwrap_or(i32::MAX))
        .bind(path.to_string_lossy().as_ref())
        .bind(line)
        .execute(db)
        .await;
        if let Err(err) = inserted {
            tracing::error!(%err, "Trajectory DB pointer insert failed");
            let gone = err
                .as_database_error()
                .is_some_and(sqlx::error::DatabaseError::is_foreign_key_violation);
            if gone {
                // The turn's workspace was deleted while it ran: so is its text.
                let sessions = HashSet::from([self.opts.root_session_id.clone()]);
                let blanked =
                    tokio::task::spawn_blocking(move || blank::sessions(&path, &sessions)).await;
                if !matches!(blanked, Ok(Ok(_))) {
                    tracing::error!(
                        ?blanked,
                        "The record of a deleted workspace was not removed yet"
                    );
                }
            }
        }
        Some(record)
    }
}

/// The user's default workspace (`resolveTurnWorkspace` for a session
/// without one); `None` when there is none or the read fails.
pub async fn default_workspace(db: &PgPool, user_id: &str) -> Option<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND is_default = true LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err, "default workspace read failed");
        None
    })
}

/// Serialises appends so concurrent turns get distinct line numbers.
static APPEND: Mutex<()> = Mutex::new(());

/// Run `work` while no turn is appended to a daily file: for everything that
/// replaces one, or a line of it would be lost.
pub fn while_closed<T>(work: impl FnOnce() -> T) -> T {
    let _guard = APPEND.lock().unwrap_or_else(PoisonError::into_inner);
    work()
}

/// `writeJsonlLine`: append `record` to the day's file under `root` and
/// return the path and its 1-based line number.
// ponytail: counts the file's lines before every append (Node caches the
// count with a size check); O(file) per turn, cache it if a day's file grows
// large enough to matter.
fn write_jsonl_line(
    record: &Value,
    root: &Path,
    now: DateTime<Utc>,
) -> std::io::Result<(PathBuf, i32)> {
    let path = file_path_for(now, root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _guard = APPEND.lock().unwrap_or_else(PoisonError::into_inner);
    let before = match std::fs::read_to_string(&path) {
        Ok(s) => s.split('\n').filter(|l| !l.is_empty()).count(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    line.push('\n');
    f.write_all(line.as_bytes())?;
    let n = i32::try_from(before + 1).unwrap_or(i32::MAX);
    Ok((path, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(root: &Path) -> RecorderOptions {
        RecorderOptions {
            root_session_id: "s".into(),
            user_id: "u".into(),
            user_message: "mail me at a@b.de".into(),
            channel: Some("api".into()),
            workspace_id: None,
            workspace_root: root.to_path_buf(),
            content_storage_off: false,
        }
    }

    /// A host that finds no secret.
    fn no_secrets() -> MaskHost {
        Arc::new(|_, _| Box::pin(async { Some(Arc::new(str::to_owned) as Mask) }))
    }

    async fn closed_db() -> PgPool {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        db.close().await;
        db
    }

    #[tokio::test]
    async fn secrets_are_hidden_in_every_text_and_no_text_is_written_without_them() {
        let host: MaskHost = Arc::new(|user, ws| {
            assert_eq!((user.as_str(), ws.as_deref()), ("u", None));
            Box::pin(async {
                let hide = |s: &str| s.replace("a@b.de-key", "[KEY]").replace("new-key", "[KEY]");
                Some(Arc::new(hide) as Mask)
            })
        });
        let db = closed_db().await;
        let dir = tempfile::tempdir().unwrap();
        let mut o = opts(dir.path());
        o.user_message = "use a@b.de-key".into();
        let r = TrajectoryRecorder::new(o, host)
            .finalize(&db, "it is new-key", Outcome::Failure, Some("401 new-key"))
            .await
            .unwrap();
        assert_eq!(r["userMessage"], "use [KEY]");
        assert_eq!(r["finalResponse"], "it is [KEY]");
        assert_eq!(r["failureReason"], "401 [KEY]");

        let unreadable: MaskHost = Arc::new(|_, _| Box::pin(async { None }));
        let dir = tempfile::tempdir().unwrap();
        let r = TrajectoryRecorder::new(opts(dir.path()), unreadable)
            .finalize(&db, "it is new-key", Outcome::Failure, Some("401 new-key"))
            .await
            .unwrap();
        for text in ["userMessage", "finalResponse", "failureReason"] {
            assert_eq!(r[text], "", "{text}");
        }
        assert_eq!(r["contentOmitted"], true);
        assert_eq!(r["outcome"], "failure");
    }

    #[test]
    fn env_opt_out_matches_node() {
        for v in ["false", " FALSE ", "0", "no", "off"] {
            assert!(disabled_by(Some(v)), "{v}");
        }
        for v in [None, Some("true"), Some(""), Some("1")] {
            assert!(!disabled_by(v), "{v:?}");
        }
    }

    #[test]
    fn path_is_utc_day_under_trajectories() {
        let t = DateTime::parse_from_rfc3339("2026-03-04T23:59:59+00:00")
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_default();
        assert_eq!(
            file_path_for(t, Path::new("/w")),
            PathBuf::from("/w/trajectories/2026-03-04.jsonl")
        );
    }

    #[test]
    fn lines_count_up_and_record_is_redacted() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rec = TrajectoryRecorder::new(opts(dir.path()), no_secrets());
        let mask: Mask = Arc::new(str::to_owned);
        let r = rec.record(Utc::now(), "ok", Outcome::Success, None, Some(&mask));
        assert_eq!(r["userMessage"], "mail me at [EMAIL]");
        assert_eq!(r["piiRedacted"], true);
        assert!(r.get("failureReason").is_none());
        assert_eq!(r["classification"], json!({"confidence": 0}));
        let now = Utc::now();
        let a = write_jsonl_line(&r, dir.path(), now).unwrap_or_else(|e| panic!("{e}"));
        let b = write_jsonl_line(&r, dir.path(), now).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((a.1, b.1), (1, 2));
        assert_eq!(a.0, b.0);
    }

    #[test]
    fn content_storage_off_disables() {
        let mut o = opts(Path::new("/nowhere"));
        o.content_storage_off = true;
        assert!(TrajectoryRecorder::new(o, no_secrets()).is_disabled());
    }

    #[test]
    fn utc_offset_crosses_year_boundary_without_using_local_day() {
        for (input, day) in [
            ("2027-01-01T00:30:00+02:00", "2026-12-31"),
            ("2026-12-31T23:30:00-02:00", "2027-01-01"),
        ] {
            let date = DateTime::parse_from_rfc3339(input)
                .unwrap()
                .with_timezone(&Utc);
            assert_eq!(
                file_path_for(date, Path::new("root")),
                Path::new("root")
                    .join("trajectories")
                    .join(format!("{day}.jsonl"))
            );
        }
    }

    #[test]
    fn concurrent_appends_keep_every_record_and_unique_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let date = DateTime::parse_from_rfc3339("2026-12-31T23:59:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut pointers = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|id| {
                    let root = dir.path();
                    scope.spawn(move || write_jsonl_line(&json!({"id": id}), root, date).unwrap())
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        pointers.sort_by_key(|p| p.1);
        assert_eq!(
            pointers.iter().map(|p| p.1).collect::<Vec<_>>(),
            (1..=16).collect::<Vec<_>>()
        );
        let lines: Vec<Value> = std::fs::read_to_string(&pointers[0].0)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let mut ids: Vec<_> = lines.iter().map(|r| r["id"].as_i64().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..16).collect::<Vec<_>>());
        for (path, line) in pointers {
            assert_eq!(path, file_path_for(date, dir.path()));
            assert!(lines[usize::try_from(line - 1).unwrap()]["id"].is_number());
        }
    }

    #[tokio::test]
    async fn finalize_opt_out_and_io_errors_never_require_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = closed_db().await;
        let make = |root: &Path, disabled| TrajectoryRecorder {
            disabled,
            ..TrajectoryRecorder::new(opts(root), no_secrets())
        };
        let missing = dir.path().join("disabled");
        assert!(
            make(&missing, true)
                .finalize(&db, "ok", Outcome::Success, None)
                .await
                .is_none()
        );
        assert!(!missing.exists());
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"block directory creation").unwrap();
        let result = make(&blocker, false)
            .finalize(&db, "reply", Outcome::Failure, Some("no model"))
            .await
            .unwrap();
        assert_eq!(result["outcome"], "failure");
        assert_eq!(result["failureReason"], "no model");
        assert_eq!(
            std::fs::read(&blocker).unwrap(),
            b"block directory creation"
        );
        // A DB insertion error must keep the valid JSONL record available.
        let valid = dir.path().join("valid");
        let result = make(&valid, false)
            .finalize(&db, "reply to a@b.de", Outcome::Success, None)
            .await
            .unwrap();
        assert_eq!(result["finalResponse"], "reply to [EMAIL]");
        let files = std::fs::read_dir(valid.join("trajectories"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 1);
        let saved: Value =
            serde_json::from_str(std::fs::read_to_string(files[0].path()).unwrap().trim()).unwrap();
        assert_eq!(saved, result);
    }

    #[test]
    fn append_benchmark_uses_isolated_data_without_timing_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let date = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let start = std::time::Instant::now();
        for n in 1..=100 {
            let (_, line) = write_jsonl_line(&json!({"text": "sample"}), dir.path(), date).unwrap();
            assert_eq!(line, n);
        }
        eprintln!("100 isolated trajectory appends: {:?}", start.elapsed());
    }
}
