//! `octipus trajectories export`: recorded runs as training JSONL for
//! offline evaluation and fine-tuning (docs/OBSERVABILITY.md).
//!
//! `chat` reads the compact daily records under `<workspace>/trajectories/`,
//! as `scripts/trajectories/export.ts` did; `tools` and `rollout` read the
//! full traces under `trajectories/traces/<day>/` ([`trace`]). An operator
//! command on the host: it runs the PII filter again over the messages, tool
//! arguments and tool descriptions it writes (not over ids, tool and model
//! names or the rest of `meta`), and its summary on stderr accounts for every
//! run it read.

mod trace;

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeDelta, Utc};
use octipus_core::config::Env;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::{ConnectOptions as _, Connection as _};

#[derive(Debug, Clone, clap::Subcommand)]
pub enum TrajectoriesCommand {
    /// Write recorded runs as training JSONL, one example per line; the
    /// summary goes to stderr.
    Export(ExportArgs),
}

/// What one exported line holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// User message and final answer, from the compact records.
    Chat,
    /// Whole conversations with tool calls and tool schemas, from full traces.
    Tools,
    /// Prompt, completion and the checks' result, from full traces.
    Rollout,
}

/// `--verified`: what the recorded checks must say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Verified {
    /// At least one check ran and none failed.
    Passed,
    /// At least one check failed.
    Failed,
    /// Every run, also one without checks.
    Any,
}

#[derive(Debug, Clone, clap::Args)]
pub struct ExportArgs {
    #[arg(long, value_enum, default_value_t = Format::Chat)]
    pub format: Format,
    /// Runs started at or after this time: `YYYY-MM-DD` (UTC) or RFC 3339.
    #[arg(long, value_parser = parse_from)]
    pub from: Option<DateTime<Utc>>,
    /// Runs started at or before this time; a date includes its whole day.
    #[arg(long, value_parser = parse_to)]
    pub to: Option<DateTime<Utc>>,
    /// Only runs that ended this way.
    #[arg(long, value_parser = ["success", "failure", "partial", "cancelled"])]
    pub outcome: Option<String>,
    /// Only runs whose recorded checks passed or failed.
    #[arg(long, value_enum, default_value_t = Verified::Any)]
    pub verified: Verified,
    /// Only runs of this model (registry name or model id).
    #[arg(long)]
    pub model: Option<String>,
    /// The workspace root that holds `trajectories/`; default: the
    /// `workspace.rootPath` setting, else `WORKSPACE_PATH`, else
    /// `~/.octipus/workspace`.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Write to this file (mode 0600, replaced when complete), not stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

fn parse_time(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| "expected YYYY-MM-DD or an RFC 3339 time".into())
}

fn parse_from(s: &str) -> Result<DateTime<Utc>, String> {
    match NaiveDate::from_str(s) {
        Ok(day) => Ok(day.and_time(NaiveTime::MIN).and_utc()),
        Err(_) => parse_time(s),
    }
}

fn parse_to(s: &str) -> Result<DateTime<Utc>, String> {
    match NaiveDate::from_str(s) {
        Ok(day) => day
            .checked_add_days(Days::new(1))
            .map(|next| next.and_time(NaiveTime::MIN).and_utc() - TimeDelta::nanoseconds(1))
            .ok_or_else(|| "date out of range".into()),
        Err(_) => parse_time(s),
    }
}

impl TrajectoriesCommand {
    /// Run the command; `env` is the process environment over the install's
    /// `.env`. Returns the exit code.
    pub async fn run(&self, env: &Env) -> i32 {
        let Self::Export(args) = self;
        let result = async {
            let (root, source) = match &args.dir {
                Some(dir) => (dir.clone(), "--dir".to_owned()),
                None => workspace_root(env).await,
            };
            eprintln!("[trajectories] workspace {} ({source})", root.display());
            write_export(args, &root)
        };
        match result.await {
            Ok(summary) => {
                eprint!("{summary}");
                0
            }
            Err(err) => {
                eprintln!("[trajectories] export failed: {err:#}");
                1
            }
        }
    }
}

/// The backend's workspace root and where it was found: the stored
/// `workspace.rootPath`, else `WORKSPACE_PATH`, else `~/.octipus/workspace`
/// (`SettingsService.get`'s order). When the database cannot be asked, the
/// source says so: the stored setting may name another directory.
async fn workspace_root(env: &Env) -> (PathBuf, String) {
    let (stored, note) = match stored_root(env).await {
        Ok(stored) => (stored, String::new()),
        Err(err) => (
            None,
            format!(
                "; the workspace.rootPath setting was not read: {err:#}; use --dir if it differs"
            ),
        ),
    };
    let (root, source) = match (stored, env.get("WORKSPACE_PATH").filter(|p| !p.is_empty())) {
        (Some(root), _) if root.is_empty() => ("./workspace".into(), "workspace.rootPath"),
        (Some(root), _) => (root, "workspace.rootPath"),
        (None, Some(path)) => (path.clone(), "WORKSPACE_PATH"),
        (None, None) => (
            format!(
                "{}/.octipus/workspace",
                env.get("HOME").map_or("", String::as_str)
            ),
            "default",
        ),
    };
    let root = std::path::absolute(&root).unwrap_or_else(|_| PathBuf::from(root));
    (root, format!("{source}{note}"))
}

/// The stored `workspace.rootPath`, `None` when it was never set.
async fn stored_root(env: &Env) -> anyhow::Result<Option<String>> {
    let embedded = env.get("STORAGE_MODE").is_some_and(|m| m == "embedded");
    let url = if embedded {
        // The running bundled server publishes its URL there.
        let info = crate::backup::Settings::from_env(env, true)
            .data_dir
            .join("postgres.json");
        let info = std::fs::read(info).context("the embedded database is not running")?;
        serde_json::from_slice::<Value>(&info)?["url"]
            .as_str()
            .map(str::to_owned)
    } else {
        env.get("DATABASE_URL").filter(|u| !u.is_empty()).cloned()
    };
    let url = url.context("DATABASE_URL is not set")?;
    let read = async {
        let mut db = sqlx::postgres::PgConnectOptions::from_str(&url)?
            .connect()
            .await?;
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT value, value_type FROM settings WHERE key = 'workspace.rootPath'",
        )
        .fetch_optional(&mut db)
        .await?;
        // The answer is in hand; a failed goodbye changes nothing.
        let _ = db.close().await;
        Ok::<_, sqlx::Error>(row)
    };
    let row = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .context("the database did not answer in 10 s")??;
    Ok(row.map(|(value, kind)| match kind.as_str() {
        "json" => serde_json::from_str(&value).unwrap_or(value),
        _ => value,
    }))
}

/// Export to `--out` (complete or not at all) or stdout.
fn write_export(args: &ExportArgs, root: &Path) -> anyhow::Result<Summary> {
    if let (Some(from), Some(to)) = (args.from, args.to) {
        anyhow::ensure!(from <= to, "--from is after --to");
    }
    let dir = root.join("trajectories");
    let Some(out) = &args.out else {
        let mut stdout = BufWriter::new(io::stdout().lock());
        let summary = export(args, &dir, &mut stdout)?;
        stdout.flush().context("cannot write to stdout")?;
        return Ok(summary);
    };
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let real_parent = parent
        .canonicalize()
        .with_context(|| format!("cannot write to {}", parent.display()))?;
    // An export there would be read back as a recording by the next one.
    if dir.canonicalize().is_ok_and(|d| real_parent.starts_with(d)) {
        anyhow::bail!("--out must be outside {}", dir.display());
    }
    // The rename below would replace a device such as /dev/null.
    if out.metadata().is_ok_and(|m| !m.is_file()) {
        anyhow::bail!("{} is not a regular file", out.display());
    }
    // tempfile creates it with mode 0600 and removes it on every error path.
    let tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("cannot write to {}", parent.display()))?;
    let mut writer = BufWriter::new(tmp);
    let summary = export(args, &dir, &mut writer)?;
    let tmp = writer.into_inner().context("cannot write the export")?;
    tmp.as_file()
        .sync_all()
        .context("cannot write the export")?;
    tmp.persist(out)
        .with_context(|| format!("cannot write {}", out.display()))?;
    Ok(summary)
}

/// What an export read and what became of it; every scanned run is in
/// exactly one of the other run counts.
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    files: usize,
    /// Files that could not be opened or read to their end.
    unreadable: usize,
    scanned: usize,
    /// Runs with at least one example, and the examples (`tools` writes one
    /// per stretch).
    exported: usize,
    examples: usize,
    filtered: usize,
    malformed: usize,
    incomplete: usize,
    skipped: BTreeMap<&'static str, usize>,
    /// Replies of exported runs that were not used, by reason.
    left_out: BTreeMap<&'static str, usize>,
}

impl Summary {
    fn skip(&mut self, reason: &'static str) {
        *self.skipped.entry(reason).or_default() += 1;
    }

    fn unreadable(&mut self, path: &Path, err: &io::Error) {
        self.unreadable += 1;
        eprintln!("[trajectories] cannot read {}: {err}", path.display());
    }

    /// The line number only: the parse error can quote the content.
    fn malformed(&mut self, path: &Path, line: usize) {
        self.malformed += 1;
        eprintln!("[trajectories] malformed: {}:{line}", path.display());
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "[trajectories] scanned {} runs in {} files ({} unreadable): wrote {} examples from {} runs, filtered {}, malformed {}, incomplete {}, skipped {}",
            self.scanned,
            self.files,
            self.unreadable,
            self.examples,
            self.exported,
            self.filtered,
            self.malformed,
            self.incomplete,
            self.skipped.values().sum::<usize>(),
        )?;
        for (reason, n) in &self.skipped {
            writeln!(f, "[trajectories] skipped {n}: {reason}")?;
        }
        for (reason, n) in &self.left_out {
            writeln!(f, "[trajectories] left out {n}: {reason}")?;
        }
        Ok(())
    }
}

/// Write the examples of `dir` (`<workspace>/trajectories`) that pass the
/// filters to `out`.
///
/// # Errors
/// A missing or unlistable directory, files of which none could be read, or
/// a failed write.
fn export(args: &ExportArgs, dir: &Path, out: &mut dyn Write) -> anyhow::Result<Summary> {
    let summary = export_files(args, dir, out)?;
    anyhow::ensure!(
        summary.unreadable == 0 || summary.scanned > 0,
        "nothing could be read in {}",
        dir.display()
    );
    Ok(summary)
}

fn export_files(args: &ExportArgs, dir: &Path, out: &mut dyn Write) -> anyhow::Result<Summary> {
    let mut summary = Summary::default();
    if args.format == Format::Chat {
        let files =
            jsonl_files(dir).with_context(|| format!("no trajectories in {}", dir.display()))?;
        export_compact(args, &files, &mut summary, out)?;
        return Ok(summary);
    }
    let traces = dir.join("traces");
    let days = sorted_entries(&traces).with_context(|| {
        format!(
            "no full traces in {} (recording them is off by default)",
            traces.display()
        )
    })?;
    for day in days.iter().filter(|d| d.is_dir()) {
        match jsonl_files(day) {
            Ok(files) => trace::export(args, &files, &mut summary, out)?,
            Err(err) => summary.unreadable(day, &err),
        }
    }
    Ok(summary)
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = std::fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

/// The `.jsonl` and `.jsonl.gz` files of `dir` by name, so a file stands
/// right before its compressed copy.
fn jsonl_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = sorted_entries(dir)?;
    files.retain(|p| {
        let name = p.to_string_lossy();
        (name.ends_with(".jsonl") || name.ends_with(".jsonl.gz")) && p.is_file()
    });
    Ok(files)
}

/// `gz` is the compressed copy of `plain`. Both exist when the daily
/// compression stopped halfway.
fn is_copy(plain: &Path, gz: &Path) -> bool {
    let mut name = plain.as_os_str().to_owned();
    name.push(".gz");
    gz.as_os_str() == name
}

/// The non-blank lines of a plain or gzipped JSONL file with their 1-based
/// numbers, read as they are asked for.
struct Lines {
    reader: Box<dyn BufRead>,
    number: usize,
}

impl Lines {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let reader: Box<dyn BufRead> = if path.extension().is_some_and(|e| e == "gz") {
            Box::new(BufReader::new(flate2::read::MultiGzDecoder::new(file)))
        } else {
            Box::new(BufReader::new(file))
        };
        Ok(Self { reader, number: 0 })
    }
}

impl Iterator for Lines {
    type Item = io::Result<(usize, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let mut line = Vec::new();
            match self.reader.read_until(b'\n', &mut line) {
                Ok(0) => return None,
                Ok(_) => self.number += 1,
                Err(err) => return Some(Err(err)),
            }
            let text = line.trim_ascii();
            if !text.is_empty() {
                return Some(Ok((self.number, text.to_vec())));
            }
        }
    }
}

/// `verification` of a record or a trace footer.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct Verification {
    #[serde(default)]
    checks: u64,
    #[serde(default)]
    failed: u64,
}

impl Verification {
    /// Fails loud like `GET /api/verification`: no check is not a pass.
    fn verified(self) -> Option<bool> {
        (self.checks > 0).then_some(self.failed == 0)
    }
}

impl ExportArgs {
    fn wants_start(&self, started: DateTime<Utc>) -> bool {
        self.from.is_none_or(|from| started >= from) && self.to.is_none_or(|to| started <= to)
    }

    fn wants_end(&self, outcome: &str, verification: Verification) -> bool {
        self.outcome.as_ref().is_none_or(|o| o == outcome)
            && match self.verified {
                Verified::Any => true,
                Verified::Passed => verification.verified() == Some(true),
                Verified::Failed => verification.verified() == Some(false),
            }
    }
}

fn scrub(text: &str) -> String {
    octipus_memory::pii::filter_pii(text).0
}

/// The PII filter over every string of a JSON value, keys included. Run on
/// the strings, not on the serialised text, so the result stays valid JSON.
fn scrub_json(value: &Value) -> Value {
    scrub_value(value, false)
}

/// [`scrub_json`], and over whole numbers too, as the recorder does: a phone
/// or card number may be sent as one. Not for tool schemas, whose numbers are
/// bounds.
fn scrub_arguments(value: &Value) -> Value {
    scrub_value(value, true)
}

fn scrub_value(value: &Value, numbers: bool) -> Value {
    match value {
        Value::String(s) => Value::String(scrub(s)),
        Value::Number(n) if numbers && !n.is_f64() => {
            let plain = n.to_string();
            let scrubbed = scrub(&plain);
            if scrubbed == plain {
                value.clone()
            } else {
                Value::String(scrubbed)
            }
        }
        Value::Array(items) => items.iter().map(|v| scrub_value(v, numbers)).collect(),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                let mut key = scrub(key);
                // Two redacted keys must not swallow one entry.
                while out.contains_key(&key) {
                    key.push('_');
                }
                out.insert(key, scrub_value(value, numbers));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The compact record (`TrajectoryRecord`), what `chat` needs of it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    root_session_id: String,
    outcome: String,
    #[serde(default)]
    classification: Classification,
    started_at: String,
    ended_at: String,
    user_message: String,
    final_response: String,
    #[serde(default)]
    steps: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    total_tokens: Option<serde_json::Number>,
    #[serde(default)]
    models_used: Vec<String>,
    channel: Option<String>,
    verification: Option<Verification>,
}

#[derive(Default, Deserialize)]
struct Classification {
    topic: Option<String>,
    complexity: Option<String>,
}

/// `TrainingExample` of src/core/trajectories/exporter.ts: same keys, same
/// order, absent values left out.
#[derive(Serialize)]
struct ChatExample {
    messages: [ChatMessage; 2],
    meta: ChatMeta,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatMeta {
    root_session_id: String,
    outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    complexity: Option<String>,
    started_at: String,
    ended_at: String,
    steps: usize,
    total_tokens: serde_json::Number,
    models_used: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
}

impl From<Record> for ChatExample {
    /// `toTrainingExample`.
    fn from(r: Record) -> Self {
        Self {
            messages: [("user", r.user_message), ("assistant", r.final_response)].map(
                |(role, text)| ChatMessage {
                    role,
                    content: scrub(&text),
                },
            ),
            meta: ChatMeta {
                root_session_id: r.root_session_id,
                outcome: r.outcome,
                topic: r.classification.topic,
                complexity: r.classification.complexity,
                started_at: r.started_at,
                ended_at: r.ended_at,
                steps: r.steps.len(),
                total_tokens: r.total_tokens.unwrap_or_else(|| 0.into()),
                models_used: r.models_used,
                channel: r.channel,
            },
        }
    }
}

fn write_line(out: &mut dyn Write, example: &impl Serialize) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(example)?;
    line.push(b'\n');
    out.write_all(&line).context("cannot write the export")
}

/// `chat`: one example per compact record.
fn export_compact(
    args: &ExportArgs,
    files: &[PathBuf],
    summary: &mut Summary,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    // The lines of a day that also has a compressed copy: the copy adds only
    // what the plain file lacks.
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    for (i, path) in files.iter().enumerate() {
        let copy_follows = files.get(i + 1).is_some_and(|next| is_copy(path, next));
        if i == 0 || !is_copy(&files[i - 1], path) {
            seen.clear();
        }
        summary.files += 1;
        let lines = match Lines::open(path) {
            Ok(lines) => lines,
            Err(err) => {
                summary.unreadable(path, &err);
                continue;
            }
        };
        for line in lines {
            let (number, line) = match line {
                Ok(line) => line,
                Err(err) => {
                    summary.unreadable(path, &err);
                    break;
                }
            };
            if copy_follows || !seen.is_empty() {
                let hash = Sha256::digest(&line).into();
                if copy_follows {
                    seen.insert(hash);
                } else if seen.contains(&hash) {
                    continue;
                }
            }
            export_record(args, path, number, &line, summary, out)?;
        }
    }
    Ok(())
}

fn export_record(
    args: &ExportArgs,
    path: &Path,
    number: usize,
    line: &[u8],
    summary: &mut Summary,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    summary.scanned += 1;
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        summary.malformed(path, number);
        return Ok(());
    };
    if value.as_object().is_some_and(serde_json::Map::is_empty) {
        summary.skip("deleted with its workspace");
        return Ok(());
    }
    if value.get("schemaVersion").is_some_and(|v| *v != 1) {
        summary.skip("unknown schemaVersion");
        return Ok(());
    }
    if value.get("contentOmitted") == Some(&Value::Bool(true)) {
        summary.skip("recorded without its texts");
        return Ok(());
    }
    let parsed = serde_json::from_value::<Record>(value)
        .ok()
        .and_then(|r| Some((parse_time(&r.started_at).ok()?, r)));
    let Some((started, record)) = parsed else {
        summary.malformed(path, number);
        return Ok(());
    };
    if !args.wants_start(started)
        || !args.wants_end(&record.outcome, record.verification.unwrap_or_default())
        || args
            .model
            .as_ref()
            .is_some_and(|m| !record.models_used.contains(m))
    {
        summary.filtered += 1;
        return Ok(());
    }
    write_line(out, &ChatExample::from(record))?;
    summary.exported += 1;
    summary.examples += 1;
    Ok(())
}

#[cfg(test)]
mod tests;
