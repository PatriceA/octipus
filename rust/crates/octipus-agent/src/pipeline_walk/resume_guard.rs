//! Known issue #57, the walker effects around a stage and a resume
//! (`src/core/agent/pipeline-manager.ts`): the live `pipeline_event`s,
//! partial-output persistence (`savePartial`), the resume watchdog
//! (`watchResume`) and the action-recovery replay review on resume
//! (`actionRecovery.reviewPipeline`).

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    Answer, Ask, PipelineEffects, PipelineManager, PipelineRow, PipelineUpdate, Result, Run,
    get_pipeline, invalid, lock, set_status, update_pipeline,
};

/// Node's `watchResume`: scheduling after review must start a stage
/// within two minutes, checked every five seconds.
pub(super) const RESUME_WINDOW: Duration = Duration::from_mins(2);
pub(super) const RESUME_POLL: Duration = Duration::from_secs(5);
/// The message of a resume that never started a stage.
pub const RESUME_WATCHDOG: &str = "Resume watchdog: no stage started within 2 minutes of scheduling. Saved checkpoints are available for recovery.";
/// `StagePartial.text` keeps the attempt's last 20,000 characters.
const PARTIAL_CHARS: usize = 20_000;

/// Copy `extra`'s keys into `target` (both objects).
pub(super) fn merge_into(target: &mut Value, extra: &Value) {
    if let (Some(t), Some(x)) = (target.as_object_mut(), extra.as_object()) {
        t.extend(x.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

/// One unreviewed `tool_actions` row of the run.
struct Action {
    id: String,
    tool_id: String,
    tool_name: String,
    status: String,
    attempt_id: Option<String>,
    /// ISO time, as Node's `toISOString`.
    created_at: String,
}

/// `describeActions`.
fn describe_actions(rows: &[Action]) -> String {
    let mut out: Vec<String> = rows
        .iter()
        .take(20)
        .map(|r| {
            let outcome = match r.status.as_str() {
                "completed" => "returned previously (finished attempt, not necessarily success)",
                "started" => "outcome unknown: no durable completion was recorded; the run may have stopped or storage may have failed",
                _ => "outcome unknown: execution was interrupted or its result did not confirm what happened",
            };
            format!(
                "- {} at {}: {outcome}; record {}",
                r.tool_name, r.created_at, r.id
            )
        })
        .collect();
    if rows.len() > 20 {
        out.push(format!("… {} additional actions", rows.len() - 20));
    }
    out.join("\n")
}

impl<E: PipelineEffects> PipelineManager<E> {
    /// `rootAgent.emit({ type: 'pipeline_event', … })` for the run's owner
    /// and session.
    pub(super) fn emit(&self, run: &Run<'_>, data: Value) {
        self.effects
            .pipeline_event(&run.cfg.user_id, &run.cfg.session_id, data);
    }

    /// `savePartial`: what attempt `attempt_id` produced so far, on the
    /// checkpoint a restart resumes from (the run's latest, or the lane's
    /// saved walk for a plan item); `None` drops it. A restart hands it to
    /// the attempt as INCOMPLETE output. Failures are logged: progress is a
    /// convenience, never the stage's result.
    pub async fn save_partial(
        &self,
        pipeline_id: &str,
        attempt_id: &str,
        item_id: Option<&str>,
        text: Option<&str>,
    ) {
        let partial = text.map(|t| {
            let chars = t.chars().count();
            let tail: String = t
                .chars()
                .skip(chars.saturating_sub(PARTIAL_CHARS))
                .collect();
            json!({ "attemptId": attempt_id, "itemId": item_id, "text": tail,
                    "at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string() })
            .to_string()
        });
        let checkpoint = sqlx::query(
            "UPDATE pipeline_checkpoints SET state = CASE WHEN $3::jsonb IS NULL THEN state - 'partial'
                    ELSE jsonb_set(state, '{partial}', $3::jsonb) END
              WHERE pipeline_id = $1::uuid AND state->>'attemptId' = $2
                AND seq = (SELECT MAX(seq) FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid)
                AND ($3::jsonb IS NOT NULL OR state ? 'partial')",
        )
        .bind(pipeline_id)
        .bind(attempt_id)
        .bind(partial.as_deref())
        .execute(&self.db)
        .await;
        // A lane's checkpoint is its saved walk.
        let lane = match item_id {
            Some(item) => sqlx::query(
                "UPDATE plan_items SET lane = CASE WHEN $3::jsonb IS NULL THEN lane #- '{walk,partial}'
                        ELSE jsonb_set(lane, '{walk,partial}', $3::jsonb) END
                  WHERE id = $1::uuid AND pipeline_id = $2::uuid AND jsonb_typeof(lane->'walk') = 'object'
                    AND ($3::jsonb IS NOT NULL OR lane->'walk' ? 'partial')",
            )
            .bind(item)
            .bind(pipeline_id)
            .bind(partial.as_deref())
            .execute(&self.db)
            .await
            .map(|_| ()),
            None => Ok(()),
        };
        if let Err(err) = checkpoint.map(|_| ()).and(lane) {
            tracing::error!(%err, pipeline_id, "Could not save the stage attempt progress");
        }
    }

    /// `watchResume`: fail the run (and cancel `cancel`) when no stage
    /// started within the window of scheduling it. An approval wait
    /// restarts the window; a finished run, a started stage or the end of
    /// the resume stop it.
    pub(super) fn watch_resume(&self, pipeline_id: &str, cancel: &CancellationToken) {
        let stop = CancellationToken::new();
        if let Some(old) = lock(&self.watchdogs).insert(pipeline_id.to_owned(), stop.clone()) {
            old.cancel();
        }
        let (db, id, cancel) = (self.db.clone(), pipeline_id.to_owned(), cancel.clone());
        let (window, poll) = self.resume_watchdog;
        tokio::spawn(async move {
            let mut since = Instant::now();
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(poll) => {}
                }
                let row = match get_pipeline(&db, &id).await {
                    Ok(row) => row,
                    Err(err) => {
                        tracing::error!(%err, pipeline_id = id, "Resume watchdog failed");
                        continue;
                    }
                };
                if stop.is_cancelled() {
                    return;
                }
                match row.as_ref().map(|p| p.status.as_str()) {
                    None | Some("completed" | "failed") => return,
                    Some("awaiting_approval") => {
                        since = Instant::now();
                        continue;
                    }
                    Some(_) if since.elapsed() < window => continue,
                    Some(_) => {}
                }
                stop.cancel();
                if let Err(err) = set_status(&db, &id, "failed", RESUME_WATCHDOG).await {
                    tracing::error!(%err, pipeline_id = id, "Resume watchdog failed");
                }
                cancel.cancel();
                return;
            }
        });
    }

    /// `clearResumeWatchdog`.
    pub(super) fn clear_resume_watchdog(&self, pipeline_id: &str) {
        if let Some(stop) = lock(&self.watchdogs).remove(pipeline_id) {
            stop.cancel();
        }
    }

    /// `actionRecovery.reviewPipeline` for a resume: the run's recorded,
    /// unreviewed tool actions (or, without any, earlier stage visits) are
    /// replayed only after a review. Plan bookkeeping is acknowledged
    /// silently; the owner's `autoApproveRecovery` or the run profile's
    /// `allowCheckpointReplay` (all actions completed) review them without
    /// asking; otherwise the owner is asked once. A refusal keeps the
    /// checkpoints and starts no stage.
    ///
    /// `after_limit`: a usage limit cut the run off and it goes on with the
    /// same work, so nobody is asked. An action whose outcome is unknown
    /// stays unreviewed: the journal still holds the next change until it is
    /// checked. Remote runs are asked as before.
    pub(super) async fn review_replay(
        &self,
        run: &Run<'_>,
        p: &PipelineRow,
        mut prior_visits: bool,
        after_limit: bool,
    ) -> Result<()> {
        let db = &self.db;
        let (user, session, id) = (&run.cfg.user_id, &run.cfg.session_id, run.id.as_str());
        // ponytail: approvals answered after their waiter died
        // (`reconcileApproved`) and live actions of this process are not
        // consulted; a resume only runs once the walk is gone.
        loop {
            let rows: Vec<Action> = sqlx::query_as::<_, (String, String, String, String, Option<String>, String)>(
                r#"SELECT id::text, tool_id, tool_name, status, attempt_id,
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') FROM tool_actions
                  WHERE user_id = $1 AND session_id = $2 AND pipeline_id = $3 AND reviewed_at IS NULL
                    AND status IN ('started', 'uncertain', 'completed') AND NOT (id::text = ANY($4))
                  ORDER BY created_at"#,
            )
            .bind(user)
            .bind(session)
            .bind(id)
            // #27: a lane's filed records keep gating that lane until the
            // coordinator resolves them; a resume review must not ack them.
            .bind(super::control::lane_filed_ids(&p.metadata))
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|(id, tool_id, tool_name, status, attempt_id, created_at)| Action {
                id,
                tool_id,
                tool_name,
                status,
                attempt_id,
                created_at,
            })
            .collect();
            let (bookkeeping, rows): (Vec<Action>, Vec<Action>) =
                rows.into_iter().partition(|r| r.tool_id == "plan");
            self.acknowledge(run, &bookkeeping, "local-plan-bookkeeping")
                .await?;
            if (rows.is_empty() && !prior_visits) || (after_limit && !run.cfg.remote) {
                return Ok(());
            }
            let automatic: Option<bool> = sqlx::query_scalar(
                "SELECT is_active AND kind = 'local' AND coalesce(preferences -> 'autoApproveRecovery' = 'true'::jsonb, false)
                   FROM users WHERE id::text = $1",
            )
            .bind(user)
            .fetch_optional(db)
            .await?;
            if automatic == Some(true) && !run.cfg.remote {
                let review = format!("automatic-recovery:{}", uuid::Uuid::new_v4());
                self.acknowledge(run, &rows, &review).await?;
                prior_visits = false;
                if rows.is_empty() {
                    return Ok(());
                }
                continue;
            }
            let grant = &p.metadata["permissionProfile"];
            let continuation = p.metadata["approvedContinuationAttemptId"].as_str();
            let replay_granted = grant["approvedBy"].as_str() == Some(user.as_str())
                && p.session_id == *session
                && (grant["profile"]["allowCheckpointReplay"] == true
                    || continuation.is_some_and(|a| {
                        !rows.is_empty() && rows.iter().all(|r| r.attempt_id.as_deref() == Some(a))
                    }))
                && rows.iter().all(|r| r.status == "completed");
            if replay_granted {
                self.acknowledge(run, &rows, &format!("run-profile:{id}"))
                    .await?;
                prior_visits = false;
                if rows.is_empty() {
                    return Ok(());
                }
                continue;
            }
            let detail = if rows.is_empty() {
                "No action records establish the effects of the previous run. Older runs and vendor-native CLI tools may have performed actions outside this journal.".to_owned()
            } else {
                describe_actions(&rows)
            };
            let summary = format!(
                "Approve this pipeline resume once, including replay permission for all {} earlier recorded actions. Resuming or rewinding reruns work from a checkpoint. Completed actions can happen again; unknown outcomes must be checked before retrying. This is permission to replay work, not confirmation that previous actions failed.\n\n{detail}",
                rows.len()
            );
            set_status(db, id, "awaiting_approval", "Waiting for resume review.").await?;
            let ask = self.effects.ask(
                id,
                Ask::Replay {
                    node: "Resume review".to_owned(),
                    summary,
                    recovery_action_ids: rows.iter().map(|r| r.id.clone()).collect(),
                },
            );
            let answer = tokio::select! {
                () = run.cancel.cancelled() => Answer::default(),
                a = ask => a,
            };
            if run.cancel.is_cancelled() {
                return Err(invalid("Resume was cancelled during its recovery review."));
            }
            if !answer.approved {
                let current = get_pipeline(db, id).await?;
                let status = match current.as_ref().map(|c| c.status.as_str()) {
                    Some("stopped") => "stopped",
                    _ => p.status.as_str(),
                };
                let summary = if p.status == "completed" {
                    p.summary.clone().unwrap_or_default()
                } else {
                    "Resume review was not approved; no stage was restarted.".to_owned()
                };
                update_pipeline(
                    db,
                    id,
                    PipelineUpdate {
                        status: Some(status),
                        summary: Some(&summary),
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
                return Err(invalid(
                    "Recovery review was not approved. Pipeline checkpoints were preserved.",
                ));
            }
            set_status(
                db,
                id,
                "planning",
                "Scheduling resume from the saved checkpoint.",
            )
            .await?;
            let review = format!("pipeline-resume:{}", uuid::Uuid::new_v4());
            self.acknowledge(run, &rows, &review).await?;
            prior_visits = false;
            if rows.is_empty() {
                return Ok(());
            }
        }
    }

    async fn acknowledge(&self, run: &Run<'_>, rows: &[Action], review: &str) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        sqlx::query(
            "UPDATE tool_actions SET reviewed_at = now(), review_id = $4
              WHERE user_id = $1 AND session_id = $2 AND id::text = ANY($3)",
        )
        .bind(&run.cfg.user_id)
        .bind(&run.cfg.session_id)
        .bind(&ids)
        .bind(review)
        .execute(&self.db)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_at_most_twenty_actions_issue57() {
        let row = |n: usize, status: &str| Action {
            id: format!("r{n}"),
            tool_id: "shell".into(),
            tool_name: "shell__run".into(),
            status: status.into(),
            attempt_id: None,
            created_at: "1970-01-01T00:00:00.000Z".into(),
        };
        let rows: Vec<Action> = (0..22)
            .map(|n| row(n, if n == 0 { "started" } else { "completed" }))
            .collect();
        let text = describe_actions(&rows);
        assert!(
            text.starts_with(
                "- shell__run at 1970-01-01T00:00:00.000Z: outcome unknown: no durable"
            )
        );
        assert_eq!(text.lines().count(), 21);
        assert!(text.ends_with("… 2 additional actions"));
    }
}
