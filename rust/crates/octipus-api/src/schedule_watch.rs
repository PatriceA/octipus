//! Watch: skip unchanged runs of a recurring scheduled agent hook
//! (docs/HOOKS.md#watch).
//!
//! A schedule may name up to five sources in `triggerConfig.watch`. Before
//! the run each is read without a model, and the results are hashed together
//! with the hook's action config into a fingerprint. The run is skipped only
//! when every source was read, the fingerprint equals the one the last run
//! recorded, and that run succeeded. A successful run records the fingerprint
//! probed after it finished, so what the run itself changed in a watched
//! source is not a change for the next one. A source that cannot be read
//! never counts as unchanged.
//!
//! A `command` source is a check of its own ([`check_commands`]): it decides by
//! its exit code and is not part of the fingerprint.
//!
//! The state (`triggerConfig.watchState`) is written only here; the hooks
//! routes drop a value a client sends.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use octipus_tools::workspace_fs::WorkspaceFs;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::cron::{DueHook, heartbeat};
use crate::routes::plugin_host::sha256_hex;
use crate::routes::recurring_tasks::hooks::rules::{WatchHook, check_schedule_watch};
use crate::schedule_actions;

/// Files up to this size are hashed by content; larger ones by size and
/// modification time.
const HASH_MAX_BYTES: u64 = 5_000_000;
/// A directory with more entries than this reads as unavailable.
const DIR_MAX_ENTRIES: usize = 1000;
/// Longest one probe may take before it counts as unavailable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest a `command` source may take.
const COMMAND_TIMEOUT_MS: u32 = 60_000;

/// The sources `hook` watches, empty when it may not carry a watch (a row
/// written around the API: a one-shot, a reminder or a digest always runs).
pub(crate) fn sources(hook: &DueHook) -> Vec<Value> {
    check_schedule_watch(&WatchHook {
        trigger: "schedule",
        trigger_config: &hook.trigger_config,
        action: &hook.action,
        action_config: &hook.action_config,
    })
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// How a watched run ended (`watchState.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    Success,
    Failed,
    /// It ended without reporting success, or never started.
    Unconfirmed,
}

/// Whether the run may be skipped: the last run succeeded and recorded this
/// fingerprint. A run in progress, failed or unconfirmed never allows it.
pub(crate) fn unchanged(trigger_config: &Value, fingerprint: Option<&str>) -> bool {
    let state = &trigger_config["watchState"];
    fingerprint
        .is_some_and(|f| state["outcome"] == "success" && state["fingerprint"].as_str() == Some(f))
}

fn is_command(source: &Value) -> bool {
    source["kind"] == "command"
}

/// What the `command` sources say about this run.
pub(crate) enum Check {
    Run,
    /// This command ended with this code: no run is needed.
    NotNeeded(String, i64),
}

/// Run the `command` sources as the owner's own shell tool, unattended: the
/// owner's permissions and execution environment decide what they may do.
/// Exit 0 means run. 126, 127 and a command that could not run at all say
/// nothing about the task: they are a problem, and the run goes ahead.
pub(crate) async fn check_commands(
    db: &PgPool,
    hook: &DueHook,
    sources: &[Value],
    ctx: &Value,
    now: DateTime<Utc>,
    problems: &mut Vec<String>,
) -> Check {
    for command in sources
        .iter()
        .filter(|s| is_command(s))
        .filter_map(|s| s["command"].as_str())
    {
        let call = json!({ "toolId": "shell", "toolAction": "run",
            "toolParams": { "command": command, "timeout": COMMAND_TIMEOUT_MS,
                "useShell": command.contains(|c| "|&;<>$`".contains(c)) } });
        let run = schedule_actions::execute_tool(db, &call, ctx, now);
        let (result, _) = Box::pin(schedule_actions::scoped(db, hook, "schedule", run)).await;
        let code = result.data.as_ref().and_then(|d| d["exitCode"].as_i64());
        match code {
            Some(0) => {}
            Some(code @ 1..126) => return Check::NotNeeded(command.to_owned(), code),
            _ => {
                let why = result
                    .error
                    .or_else(|| code.map(|c| format!("exit code {c}")))
                    .unwrap_or_else(|| "it did not finish".into());
                problems.push(format!("command: {why}"));
            }
        }
    }
    Check::Run
}

/// Read every source and hash the observations with the action config.
/// `None` when one could not be read, which `problems` then names.
pub(crate) async fn probe(
    db: &PgPool,
    state: Option<&Arc<AppState>>,
    hook: &DueHook,
    sources: &[Value],
    problems: &mut Vec<String>,
) -> Option<String> {
    let probed: Vec<&Value> = sources.iter().filter(|s| !is_command(s)).collect();
    let read = futures_util::future::join_all(probed.iter().map(|source| async move {
        tokio::time::timeout(PROBE_TIMEOUT, read_source(db, state, hook, source))
            .await
            .unwrap_or_else(|_| Err(format!("Timed out after {PROBE_TIMEOUT:?}")))
    }))
    .await;
    let mut values = Vec::with_capacity(read.len());
    for (source, value) in probed.iter().zip(read) {
        match value {
            Ok(v) => values.push(v),
            Err(reason) => {
                tracing::info!(hook_id = %hook.id, kind = %source["kind"], reason,
                    "Watched schedule: a source could not be read");
                let kind = source["kind"].as_str().unwrap_or_default();
                problems.push(format!(
                    "{kind}: {}",
                    reason.chars().take(300).collect::<String>()
                ));
            }
        }
    }
    (!probed.is_empty() && values.len() == probed.len())
        .then(|| fingerprint(&hook.action_config, sources, &values))
}

fn fingerprint(action: &Value, sources: &[Value], values: &[Value]) -> String {
    sha256_hex(&crate::monitor_events::canonical(&json!({
        "v": 1, "action": action, "watch": sources, "values": values,
    })))
}

async fn read_source(
    db: &PgPool,
    state: Option<&Arc<AppState>>,
    hook: &DueHook,
    source: &Value,
) -> Result<Value, String> {
    let user = hook.user_id.as_str();
    let text = |key: &str| source[key].as_str().unwrap_or_default();
    if source["kind"] == "tasks" {
        return tasks(db, user).await;
    }
    let state = state.ok_or("the install is not ready")?;
    match text("kind") {
        // The extracted article text, not the raw HTML, so a rotating ad slot
        // or a per-request nonce does not count as a change.
        "url" => crate::routes::plugin_host::watched_page(state, db, user, text("url")).await,
        "file" => {
            let fs = owner_files(db, state, hook).await?;
            let path = fs
                .resolve(text("path"))
                .map_err(|_| fs.refusal_message(text("path")))?;
            tokio::task::spawn_blocking(move || observe_path(Path::new(&path)))
                .await
                .map_err(|e| e.to_string())?
        }
        "inbox" => heartbeat::recent_inbox_ids(state, user, Utc::now())
            .await
            .map(Value::from),
        "github_prs" => heartbeat::failing_pr_keys(state, db, user)
            .await
            .map(Value::from),
        other => Err(format!("Unknown source \"{other}\"")),
    }
}

/// The owner's personal board: a task added, edited, completed or deleted
/// moves the count or the latest update.
async fn tasks(db: &PgPool, user: &str) -> Result<Value, String> {
    let (count, latest): (i64, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT count(*), max(updated_at)::text FROM tasks WHERE user_id = $1::uuid AND {}",
        heartbeat::personal("tasks.workspace_id")
    )))
    .bind(user)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(json!({ "count": count, "latest": latest }))
}

/// The files of the hook's workspace. A shared space's are not watched.
async fn owner_files(
    db: &PgPool,
    state: &Arc<AppState>,
    hook: &DueHook,
) -> Result<WorkspaceFs, String> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT h.workspace_id::text, w.kind::text FROM hooks h
           LEFT JOIN workspaces w ON w.id = h.workspace_id WHERE h.id = $1::uuid",
    )
    .bind(&hook.id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let (workspace, kind) = row.ok_or("The schedule was deleted")?;
    if workspace.is_some() && kind.as_deref() != Some("personal") {
        return Err("A schedule in a shared space cannot watch files".into());
    }
    let settings = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    }
    .ok_or("the settings are not ready")?;
    let config = crate::routes::tools::workspace_config(&settings.service);
    let root = crate::agent_host::workspace_root(
        db,
        &config.root_path,
        &hook.user_id,
        workspace.as_deref(),
    )
    .await;
    Ok(WorkspaceFs::with_root(
        &root.to_string_lossy(),
        &config.additional_paths,
    ))
}

fn modified_ms(meta: &std::fs::Metadata) -> Result<String, String> {
    let at = meta.modified().map_err(|e| e.to_string())?;
    Ok(at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string())
}

/// A file's content hash, a directory's listing, or that nothing is there
/// (yet): its appearing is a change.
fn observe_path(path: &Path) -> Result<Value, String> {
    let text = |e: std::io::Error| e.to_string();
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "exists": false }));
        }
        Err(e) => return Err(text(e)),
    };
    if meta.is_file() {
        if meta.len() > HASH_MAX_BYTES {
            return Ok(
                json!({ "type": "file", "size": meta.len(), "modified": modified_ms(&meta)? }),
            );
        }
        let bytes = std::fs::read(path).map_err(text)?;
        return Ok(
            json!({ "type": "file", "sha256": octipus_security::crypto::sha256_hex(&bytes) }),
        );
    }
    if !meta.is_dir() {
        return Err("Not a file or directory".into());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path).map_err(text)? {
        if entries.len() == DIR_MAX_ENTRIES {
            return Err(format!("More than {DIR_MAX_ENTRIES} entries"));
        }
        let entry = entry.map_err(text)?;
        // Not followed: a link is observed as itself.
        let m = entry.metadata().map_err(text)?;
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            m.is_dir(),
            m.len(),
            modified_ms(&m)?,
        ));
    }
    entries.sort();
    Ok(json!({ "type": "dir", "entries": entries }))
}

fn state_json(fingerprint: Option<&str>, outcome: &str, run: &str, at: DateTime<Utc>) -> String {
    json!({
        "fingerprint": fingerprint, "outcome": outcome, "runId": run,
        "at": at.to_rfc3339_opts(SecondsFormat::Millis, true),
    })
    .to_string()
}

const SET_STATE: &str = "UPDATE hooks SET trigger_config = coalesce(trigger_config, '{}'::jsonb)
      || jsonb_build_object('watchState', $2::jsonb) WHERE id = $1::uuid";

/// Mark a run as started, whatever was stored: never a baseline for a skip.
/// Only this run may record its outcome. Its id.
pub(crate) async fn start(db: &PgPool, hook: &DueHook) -> String {
    let run = uuid::Uuid::new_v4().to_string();
    if let Err(err) = sqlx::query(SET_STATE)
        .bind(&hook.id)
        .bind(state_json(None, "running", &run, Utc::now()))
        .execute(db)
        .await
    {
        tracing::error!(%err, hook_id = %hook.id, "Could not mark the watched schedule as running");
    }
    run
}

/// Record how `run` ended, only while it is still the latest run started, so
/// an older overlapping run finishing last never overwrites a newer one.
pub(crate) async fn finish(
    db: &PgPool,
    hook: &DueHook,
    run: &str,
    ended: Ended,
    fingerprint: Option<&str>,
) {
    let outcome = match ended {
        Ended::Success => "success",
        Ended::Failed => "failed",
        Ended::Unconfirmed => "unconfirmed",
    };
    if let Err(err) = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{SET_STATE} AND trigger_config->'watchState'->>'runId' = $3"
    )))
    .bind(&hook.id)
    .bind(state_json(fingerprint, outcome, run, Utc::now()))
    .bind(run)
    .execute(db)
    .await
    {
        tracing::error!(%err, hook_id = %hook.id, "Could not record the watched schedule's outcome");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(fingerprint: &Value, outcome: &str) -> Value {
        json!({ "watchState": { "fingerprint": fingerprint, "outcome": outcome, "runId": "r", "at": "" } })
    }

    #[test]
    fn only_an_equal_fingerprint_after_a_success_skips() {
        let ok = stored(&json!("abc"), "success");
        assert!(unchanged(&ok, Some("abc")));
        assert!(!unchanged(&ok, Some("def")));
        assert!(!unchanged(&ok, None), "an unreadable source never skips");
        for outcome in ["running", "failed", "unconfirmed", "done"] {
            assert!(
                !unchanged(&stored(&json!("abc"), outcome), Some("abc")),
                "{outcome}"
            );
        }
        assert!(!unchanged(&stored(&Value::Null, "success"), Some("abc")));
        assert!(!unchanged(&json!({}), Some("abc")));
    }

    #[test]
    fn the_fingerprint_covers_the_prompt_the_list_and_what_was_read() {
        let watch = [json!({"kind": "tasks"})];
        let action = json!({"orchestrated": true, "agentPrompt": "a"});
        let read = [json!({"count": 3, "latest": "t"})];
        let base = fingerprint(&action, &watch, &read);
        // Key order is not a change.
        assert_eq!(
            base,
            fingerprint(
                &json!({"agentPrompt": "a", "orchestrated": true}),
                &watch,
                &[json!({"latest": "t", "count": 3})]
            )
        );
        assert_ne!(
            base,
            fingerprint(
                &json!({"orchestrated": true, "agentPrompt": "b"}),
                &watch,
                &read
            )
        );
        assert_ne!(
            base,
            fingerprint(&action, &watch, &[json!({"count": 4, "latest": "t"})])
        );
        assert_ne!(
            base,
            fingerprint(&action, &[json!({"kind": "inbox"})], &read)
        );
    }

    #[test]
    fn a_path_is_observed_by_content_listing_or_absence() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        assert_eq!(observe_path(&file).unwrap(), json!({"exists": false}));
        std::fs::write(&file, "one").unwrap();
        let one = observe_path(&file).unwrap();
        // Rewritten with the same content: no change.
        std::fs::write(&file, "one").unwrap();
        assert_eq!(observe_path(&file).unwrap(), one);
        std::fs::write(&file, "two").unwrap();
        assert_ne!(observe_path(&file).unwrap(), one);
        let listing = observe_path(dir.path()).unwrap();
        assert_eq!(observe_path(dir.path()).unwrap(), listing);
        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        assert_ne!(observe_path(dir.path()).unwrap(), listing);
        for i in 0..DIR_MAX_ENTRIES {
            std::fs::write(dir.path().join(format!("f{i}")), "").unwrap();
        }
        assert!(observe_path(dir.path()).unwrap_err().contains("More than"));
        // Never opened: reading a device or a pipe could block forever.
        assert!(observe_path(Path::new("/dev/null")).is_err());
    }
}
