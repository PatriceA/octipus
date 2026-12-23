//! Limits and reports of recurring schedules (docs/HOOKS.md):
//!
//! - a pause after failed agent runs that grows from 15 minutes to 4 hours,
//!   so a broken schedule does not spend tokens at its full pace;
//! - `triggerConfig.maxRunsPerDay`, only where the owner sets it;
//! - the closing line of a scheduled agent's answer: `NO_UPDATE` (stay
//!   quiet, only where the owner allows it) or `TASK_FAILED: <reason>`;
//! - one notice when a watched source stays unreadable.
//!
//! What it remembers is in `triggerConfig.runState`, which only the server
//! writes.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::cron::{DueHook, truthy};
use crate::routes::plugin_host::sha256_hex;

/// A source must stay unreadable this long before the owner is told.
const PROBLEM_AFTER: Duration = Duration::minutes(10);

fn recurring(hook: &DueHook) -> bool {
    truthy(hook.trigger_config.get("cronExpression"))
        && !truthy(hook.trigger_config.get("scheduledAt"))
}

/// A recurring run that asks a model.
fn recurring_agent(hook: &DueHook) -> bool {
    hook.action == "spawn_agent" && recurring(hook)
}

/// The pause after the `n`th failure in a row.
fn pause(n: i64) -> Duration {
    Duration::minutes((15 << (n - 1).clamp(0, 4)).min(240))
}

/// The failures so far, `None` once the owner changed what the run does.
fn failures(hook: &DueHook) -> Option<(i64, DateTime<Utc>)> {
    let f = &hook.trigger_config["runState"]["failures"];
    if f["action"].as_str()? != action_hash(hook) {
        return None;
    }
    let until = DateTime::parse_from_rfc3339(f["until"].as_str()?).ok()?;
    Some((f["count"].as_i64()?, until.with_timezone(&Utc)))
}

fn action_hash(hook: &DueHook) -> String {
    sha256_hex(&crate::monitor_events::canonical(&hook.action_config))
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Why this run waits, with its detail for the execution log.
pub(crate) async fn held(
    db: &PgPool,
    hook: &DueHook,
    now: DateTime<Utc>,
) -> Result<Option<(&'static str, Value)>, sqlx::Error> {
    if recurring_agent(hook)
        && let Some((count, until)) = failures(hook)
        && now < until
    {
        return Ok(Some((
            "backoff",
            json!({ "failures": count, "until": iso(until) }),
        )));
    }
    let limit = hook.trigger_config["maxRunsPerDay"].as_i64();
    if let Some(limit) = limit.filter(|n| *n > 0 && recurring(hook)) {
        let runs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM hook_executions
              WHERE hook_id = $1::uuid AND source = 'hook' AND status IN ('success', 'error')
                AND created_at > $2::timestamptz - interval '24 hours'",
        )
        .bind(&hook.id)
        .bind(iso(now))
        .fetch_one(db)
        .await?;
        if runs >= limit {
            return Ok(Some(("daily_limit", json!({ "limit": limit }))));
        }
    }
    Ok(None)
}

/// Merge `patch` into `runState`; a null drops its key.
async fn remember(db: &PgPool, hook: &DueHook, patch: &Value) {
    if let Err(err) = sqlx::query(
        "UPDATE hooks SET trigger_config = coalesce(trigger_config, '{}'::jsonb)
           || jsonb_build_object('runState', jsonb_strip_nulls(
                coalesce(trigger_config->'runState', '{}'::jsonb) || $2::jsonb))
          WHERE id = $1::uuid",
    )
    .bind(&hook.id)
    .bind(patch.to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, hook_id = %hook.id, "Could not store the schedule's run state");
    }
}

/// Count a failed agent run, or forget the streak after a success.
pub(crate) async fn ended(db: &PgPool, hook: &DueHook, failed: bool, now: DateTime<Utc>) {
    if failed && recurring_agent(hook) {
        let count = failures(hook).map_or(0, |(n, _)| n) + 1;
        let until = iso(now + pause(count));
        let failures = json!({ "count": count, "until": until, "action": action_hash(hook) });
        remember(db, hook, &json!({ "failures": failures })).await;
    } else if !failed && !hook.trigger_config["runState"]["failures"].is_null() {
        remember(db, hook, &json!({ "failures": null })).await;
    }
}

/// Keep since when watched sources cannot be read. True when the owner is to
/// be told: once, and only if it lasts. A blip is no news.
pub(crate) async fn problems(
    db: &PgPool,
    hook: &DueHook,
    reasons: &[String],
    now: DateTime<Utc>,
) -> bool {
    let stored = &hook.trigger_config["runState"]["problem"];
    if reasons.is_empty() {
        if !stored.is_null() {
            remember(db, hook, &json!({ "problem": null })).await;
        }
        return false;
    }
    let since = stored["since"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(now, |d| d.with_timezone(&Utc));
    let told = stored["told"] == true;
    let tell = !told && now - since >= PROBLEM_AFTER;
    let problem = json!({ "since": iso(since), "told": told || tell, "reasons": reasons });
    remember(db, hook, &json!({ "problem": problem })).await;
    tell
}

// ── the closing line ────────────────────────────────────────────────────

const NO_UPDATE: &str = "NO_UPDATE";
const TASK_FAILED: &str = "TASK_FAILED";

/// The owner allows a run to end without a message.
pub(crate) fn may_stay_quiet(config: &Value) -> bool {
    config["quietWhenNothingNew"] == true
}

/// What a scheduled agent is told about ending its run.
pub(crate) fn instructions(quiet: bool) -> String {
    let news = if quiet {
        format!(
            " If there is nothing new the user should hear about, answer only `{NO_UPDATE}`; the user is then not messaged."
        )
    } else {
        String::new()
    };
    format!(
        "SCHEDULED RUN. Nobody is reading along. If you could not do this task, end your answer with the line `{TASK_FAILED}: <why, in one sentence>`.{news}"
    )
}

/// How the agent ended its answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Closing {
    Answer,
    NoUpdate,
    Failed(String),
}

/// The answer without its closing line, and what that line says. The
/// `_Sources: …_` footer the agent service adds comes after it.
pub(crate) fn closing(answer: &str, quiet: bool) -> (&str, Closing) {
    let trimmed = match answer.trim_end().rsplit_once('\n') {
        Some((above, last)) if last.starts_with("_Sources: ") => above.trim_end(),
        _ => answer.trim_end(),
    };
    let (body, last) = trimmed.rsplit_once('\n').unwrap_or(("", trimmed));
    let line = last.trim_matches(|c: char| c.is_whitespace() || matches!(c, '`' | '*'));
    if quiet && line.trim_matches(['`', '*', '.']) == NO_UPDATE {
        return (body.trim_end(), Closing::NoUpdate);
    }
    if let Some(rest) = line.strip_prefix(TASK_FAILED)
        && (rest.is_empty() || rest.starts_with([':', '`', '*']))
    {
        let why = rest.trim_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '`' | '*'));
        let why = if why.is_empty() {
            "The agent reported that it could not do the task"
        } else {
            why
        };
        return (body.trim_end(), Closing::Failed(why.to_owned()));
    }
    (answer, Closing::Answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_grows_from_a_quarter_hour_to_four_hours() {
        let minutes: Vec<i64> = (1..8).map(|n| pause(n).num_minutes()).collect();
        assert_eq!(minutes, [15, 30, 60, 120, 240, 240, 240]);
        assert_eq!(pause(i64::MAX).num_minutes(), 240);
    }

    #[test]
    fn the_closing_line_is_read_only_at_the_end() {
        let failed = |s: &str| Closing::Failed(s.to_owned());
        assert_eq!(closing("All good.", true), ("All good.", Closing::Answer));
        assert_eq!(closing("NO_UPDATE", true), ("", Closing::NoUpdate));
        assert_eq!(
            closing("Checked.\n\n`NO_UPDATE`.\n", true).1,
            Closing::NoUpdate
        );
        assert_eq!(
            closing("NO_UPDATE\n\n_Sources: classifier(general)_", true),
            ("", Closing::NoUpdate)
        );
        // Without the owner's leave it is an answer like any other.
        assert_eq!(closing("NO_UPDATE", false), ("NO_UPDATE", Closing::Answer));
        assert_eq!(
            closing("I tried.\n**TASK_FAILED: no access to the repo**", false),
            ("I tried.", failed("no access to the repo"))
        );
        assert_eq!(
            closing("TASK_FAILED", false).1,
            failed("The agent reported that it could not do the task")
        );
        for text in [
            "TASK_FAILED: x\nThen it worked.",
            "The log says TASK_FAILED: x",
            "TASK_FAILED_JOBS are listed above",
        ] {
            assert_eq!(closing(text, true), (text, Closing::Answer));
        }
    }
}
