//! Trajectory recorder (src/core/trajectories/recorder.ts): one root turn is
//! written as one JSONL line under `<workspace>/trajectories/YYYY-MM-DD.jsonl`
//! plus a pointer row in `trajectory_runs`.
//!
//! Like Node, recording never fails the turn: every write error is logged and
//! swallowed. `TRAJECTORY_LOGGING=false` (or `0`/`no`/`off`), or a session
//! whose text stays in its own rows (`contentStorageOff`), records nothing.
// ponytail: the root turn feeds no steps, models or tokens (Node's
// `handleMessage` does not either: only `setClassification` + `finalize`).
// The step/token accumulators join when a caller records them.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::classifier::Classification;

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
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
        }
    }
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

/// Observer of one root turn: create it when the turn starts, call
/// [`TrajectoryRecorder::finalize`] once.
#[derive(Debug)]
pub struct TrajectoryRecorder {
    opts: RecorderOptions,
    started_at: DateTime<Utc>,
    classification: Value,
    disabled: bool,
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
    pub fn new(opts: RecorderOptions) -> Self {
        Self {
            disabled: logging_disabled() || opts.content_storage_off,
            opts,
            started_at: Utc::now(),
            classification: to_classification(None),
        }
    }

    /// The recorder writes nothing.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled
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
    ) -> Value {
        let (user, user_red) = redact(&self.opts.user_message);
        let (resp, resp_red) = redact(final_response);
        let mut r = json!({
            "schemaVersion": 1,
            "rootSessionId": self.opts.root_session_id,
            "userId": self.opts.user_id,
            "startedAt": iso(self.started_at),
            "endedAt": iso(ended_at),
            "userMessage": user,
            "classification": self.classification,
            "steps": [],
            "finalResponse": resp,
            "outcome": outcome.as_str(),
        });
        // JSON.stringify drops `undefined` members.
        if let Some(f) = failure_reason {
            r["failureReason"] = json!(f);
        }
        r["totalTokens"] = json!(0);
        r["modelsUsed"] = json!([]);
        r["expertsUsed"] = json!([]);
        r["piiRedacted"] = json!(user_red || resp_red);
        if let Some(c) = &self.opts.channel {
            r["channel"] = json!(c);
        }
        r
    }

    /// `finalize`: append the JSONL line and insert the pointer row. Returns
    /// the record, or `None` when the recorder is disabled.
    pub async fn finalize(
        self,
        db: &PgPool,
        final_response: &str,
        outcome: Outcome,
        failure_reason: Option<&str>,
    ) -> Option<Value> {
        if self.disabled {
            return None;
        }
        let ended_at = Utc::now();
        let record = self.record(ended_at, final_response, outcome, failure_reason);
        let (path, line) = match write_jsonl_line(&record, &self.opts.workspace_root, ended_at) {
            Ok(w) => w,
            Err(err) => {
                tracing::error!(%err, "Trajectory JSONL write failed");
                return Some(record);
            }
        };
        let inserted = sqlx::query(
            "INSERT INTO trajectory_runs (user_id, workspace_id, root_session_id, outcome, started_at, ended_at, total_tokens, jsonl_path, jsonl_line)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4::trajectory_outcome, $5::timestamptz, $6::timestamptz, 0, $7, $8)",
        )
        .bind(&self.opts.user_id)
        .bind(self.opts.workspace_id.as_deref())
        .bind(&self.opts.root_session_id)
        .bind(outcome.as_str())
        .bind(iso(self.started_at))
        .bind(iso(ended_at))
        .bind(path.to_string_lossy().as_ref())
        .bind(line)
        .execute(db)
        .await;
        if let Err(err) = inserted {
            tracing::error!(%err, "Trajectory DB pointer insert failed");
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
        let rec = TrajectoryRecorder::new(opts(dir.path()));
        let r = rec.record(Utc::now(), "ok", Outcome::Success, None);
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
        assert!(TrajectoryRecorder::new(o).is_disabled());
    }
}
