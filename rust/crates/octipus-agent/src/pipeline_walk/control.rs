//! Coordinator controls over a stored run, the Rust side of the root
//! pipeline tools (`resume_pipeline` with `itemId`/`fromStage`,
//! `update_pipeline_items resumeLanes`). Known issues #35 and #49: a stage
//! rewind names the item it applies to, a settled item is never re-entered,
//! and a lane is only reported resumed once its next stage was scheduled.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    PipelineEffects, PipelineManager, PlanItem, Result, RunConfig, StageSpec, WalkState, compile,
    get_checkpoint, get_nodes, get_pipeline, get_plan_items, invalid, lane_of, lane_walks,
    save_lane,
};

/// How long [`PipelineManager::resume_lanes`] waits for a lane's next stage
/// to be scheduled before it reports the lane as not resumed.
const SCHEDULE_WAIT: Duration = Duration::from_secs(30);

/// One lane in a `resumeLanes` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneResume {
    pub item_id: String,
    /// The lane's next stage was scheduled.
    pub resumed: bool,
    /// Why it was not resumed.
    pub reason: Option<String>,
}

impl LaneResume {
    fn refused(item_id: &str, reason: impl Into<String>) -> Self {
        Self {
            item_id: item_id.to_owned(),
            resumed: false,
            reason: Some(reason.into()),
        }
    }
}

/// The one item `wanted` names (a full id or a unique prefix).
fn find_item<'a>(items: &'a [PlanItem], wanted: &str) -> Result<&'a PlanItem> {
    let found: Vec<&PlanItem> = items
        .iter()
        .filter(|i| i.id == wanted || i.id.starts_with(wanted))
        .collect();
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(invalid(format!("Plan item {wanted} not found."))),
        _ => Err(invalid(format!("Plan item {wanted} is ambiguous."))),
    }
}

fn settled(item: &PlanItem) -> Option<String> {
    matches!(item.status.as_str(), "done" | "skipped").then(|| {
        format!(
            "Plan item \"{}\" ({}) is {}; reopen it (set it to pending) before resuming it.",
            item.title, item.id, item.status
        )
    })
}

/// `laneHistory` `started` entries for one item.
fn starts(meta: &Value, item: &str) -> usize {
    meta["laneHistory"].as_array().map_or(0, |h| {
        h.iter()
            .filter(|e| e["event"] == "started" && e["itemId"] == item)
            .count()
    })
}

/// Ids of the lanes the walker was asked to pick up again while it runs
/// (`resumeRequested`); the lane loop drops them from its blocked set.
pub(super) async fn resume_requests(db: &PgPool, pipeline_id: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid
           AND lane->>'state' = 'blocked' AND lane->'resumeRequested' = 'true'::jsonb",
    )
    .bind(pipeline_id)
    .fetch_all(db)
    .await?)
}

impl<E: PipelineEffects + 'static> PipelineManager<E> {
    /// `resume_pipeline` with an explicit target (#35). Without `from_stage`
    /// and `item` this is a plain [`Self::resume`]. With `from_stage`, the
    /// rewind applies to one item: `item` names it; without it the run's
    /// single serial item is used, and a run with plan-item lanes refuses,
    /// naming the candidates. A `done` or `skipped` item is never re-entered.
    /// A lane item continues in its kept worktree from `from_stage`; a
    /// serial item from its newest checkpoint, moved to `from_stage`.
    ///
    /// # Errors
    /// The refusals above, an unknown stage, or [`Self::resume`]'s.
    pub async fn resume_target(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        item: Option<&str>,
        from_stage: Option<&str>,
    ) -> Result<String> {
        let db = &self.db;
        let items = get_plan_items(db, pipeline_id).await?;
        let walks = lane_walks(db, pipeline_id).await?;
        let target = match item {
            Some(wanted) => Some(find_item(&items, wanted)?),
            None if from_stage.is_some() && !walks.is_empty() => {
                let mut open: Vec<String> = items
                    .iter()
                    .filter(|i| walks.contains_key(&i.id) && settled(i).is_none())
                    .map(|i| format!("\"{}\" ({})", i.title, i.id))
                    .collect();
                open.sort();
                return Err(invalid(format!(
                    "fromStage needs an itemId: this run has plan-item lanes, so a rewind must name the lane it applies to. Candidates: {}.",
                    if open.is_empty() {
                        "none".to_owned()
                    } else {
                        open.join(", ")
                    }
                )));
            }
            None => None,
        };
        if let Some(why) = target.and_then(settled) {
            return Err(invalid(why));
        }
        let Some(stage) = from_stage else {
            return match target {
                Some(t) if walks.contains_key(&t.id) => {
                    let r = self
                        .resume_lanes(cfg, pipeline_id, specs, std::slice::from_ref(&t.id))
                        .await?;
                    lane_result(&r)
                }
                _ => self.resume_scheduled(cfg, pipeline_id, specs).await,
            };
        };
        let node_key = self.body_node(pipeline_id, specs, stage).await?;
        if let Some(t) = target.filter(|t| walks.contains_key(&t.id)) {
            let mut walk = WalkState::hydrate(&walks[&t.id])
                .ok_or_else(|| invalid(format!("Lane {} holds no readable checkpoint.", t.id)))?;
            walk.cursor.clone_from(&node_key);
            walk.attempt_id = None;
            walk.partial = None;
            save_lane(db, &t.id, json!({ "walk": walk.to_json() })).await?;
            let r = self
                .resume_lanes(cfg, pipeline_id, specs, std::slice::from_ref(&t.id))
                .await?;
            return lane_result(&r);
        }
        let (seq, saved) = get_checkpoint(db, pipeline_id, None)
            .await?
            .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} has no checkpoint.")))?;
        let mut walk = WalkState::hydrate(&saved)
            .ok_or_else(|| invalid(format!("Checkpoint {seq} holds no readable walk state.")))?;
        let current = walk.current_item_id.clone();
        if let Some(t) = target
            && current.as_deref() != Some(t.id.as_str())
        {
            return Err(invalid(format!(
                "Plan item \"{}\" is not the run's saved item ({}); it cannot be rewound to \"{stage}\".",
                t.title,
                current.as_deref().unwrap_or("none")
            )));
        }
        if let Some(why) = current
            .as_deref()
            .and_then(|c| items.iter().find(|i| i.id == c))
            .and_then(settled)
        {
            return Err(invalid(why));
        }
        walk.cursor.clone_from(&node_key);
        walk.attempt_id = None;
        walk.partial = None;
        sqlx::query(
            "UPDATE pipeline_checkpoints SET state = $3::jsonb, node_key = $4
              WHERE pipeline_id = $1::uuid AND seq = $2",
        )
        .bind(pipeline_id)
        .bind(seq)
        .bind(walk.to_json().to_string())
        .bind(&node_key)
        .execute(db)
        .await?;
        self.resume_scheduled(cfg, pipeline_id, specs).await
    }

    fn spawn_resume(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
    ) -> tokio::task::JoinHandle<Result<String>> {
        let (m, cfg, id, specs) = (
            Arc::clone(self),
            cfg.clone(),
            pipeline_id.to_owned(),
            specs.to_vec(),
        );
        tokio::spawn(async move { m.resume(&cfg, &id, &specs, None, false).await })
    }

    /// [`Self::resume`] in the background, answered once the walk is
    /// scheduled (the run left its stopped state) or the resume refused.
    async fn resume_scheduled(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
    ) -> Result<String> {
        let task = self.spawn_resume(cfg, pipeline_id, specs);
        let deadline = tokio::time::Instant::now() + SCHEDULE_WAIT;
        loop {
            if task.is_finished() {
                return task.await.map_err(|e| invalid(e.to_string()))?;
            }
            let status = get_pipeline(&self.db, pipeline_id)
                .await?
                .map(|p| p.status)
                .unwrap_or_default();
            if matches!(status.as_str(), "running" | "awaiting_approval")
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(format!("Pipeline {pipeline_id} resumed."));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The loop-body node `stage` names (a node key or a stage name).
    async fn body_node(
        &self,
        pipeline_id: &str,
        specs: &[StageSpec],
        stage: &str,
    ) -> Result<String> {
        let (_, graph) = compile(specs, None)?;
        let nodes = get_nodes(&self.db, pipeline_id).await?;
        let key = nodes
            .iter()
            .find(|n| n.node_key == stage)
            .or_else(|| nodes.iter().find(|n| n.name == stage))
            .map(|n| n.node_key.clone())
            .ok_or_else(|| invalid(format!("Stage \"{stage}\" is not part of this run.")))?;
        if graph
            .nodes
            .iter()
            .any(|n| n.key == key && n.parent_key.is_some())
        {
            Ok(key)
        } else {
            Err(invalid(format!(
                "Stage \"{stage}\" is not a per-item stage; only stages inside the plan loop can be resumed for an item."
            )))
        }
    }

    /// `update_pipeline_items resumeLanes` (#35, #49): each blocked lane
    /// whose block is cleared is picked up again. On a running run the lane
    /// loop takes it at its next tick; on a paused or stopped run the run
    /// resumes. A lane is reported resumed only once its next stage was
    /// scheduled (a new `started` entry); otherwise it comes back with the
    /// reason it is still blocked.
    ///
    /// # Errors
    /// Database failures.
    pub async fn resume_lanes(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        lanes: &[String],
    ) -> Result<Vec<LaneResume>> {
        let db = &self.db;
        let p = get_pipeline(db, pipeline_id)
            .await?
            .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
        let items = get_plan_items(db, pipeline_id).await?;
        let mut out = Vec::new();
        let mut wanted: Vec<(String, usize)> = Vec::new();
        for raw in lanes {
            let item = match find_item(&items, raw) {
                Ok(i) => i,
                Err(e) => {
                    out.push(LaneResume::refused(raw, e.to_string()));
                    continue;
                }
            };
            if let Some(why) = settled(item) {
                out.push(LaneResume::refused(&item.id, why));
                continue;
            }
            let lane = lane_of(db, &item.id).await?;
            if lane["state"] != "blocked" {
                out.push(LaneResume::refused(
                    &item.id,
                    format!(
                        "Lane is {}, not blocked; nothing to resume.",
                        lane["state"].as_str().unwrap_or("not started")
                    ),
                ));
                continue;
            }
            if let Some(why) = self.lane_still_blocked(&p.metadata, &item.id).await? {
                out.push(LaneResume::refused(&item.id, why));
                continue;
            }
            wanted.push((item.id.clone(), starts(&p.metadata, &item.id)));
        }
        if wanted.is_empty() {
            return Ok(out);
        }
        let task = match p.status.as_str() {
            "completed" | "failed" => {
                for (id, _) in wanted {
                    out.push(LaneResume::refused(
                        &id,
                        format!("Pipeline is {}; start a new run instead.", p.status),
                    ));
                }
                return Ok(out);
            }
            "running" | "awaiting_approval" | "planning" => {
                for (id, _) in &wanted {
                    save_lane(db, id, json!({ "resumeRequested": true })).await?;
                }
                None
            }
            _ => Some(self.spawn_resume(cfg, pipeline_id, specs)),
        };
        let deadline = tokio::time::Instant::now() + SCHEDULE_WAIT;
        let mut pending = wanted;
        let mut failure: Option<String> = None;
        while !pending.is_empty() {
            let meta = get_pipeline(db, pipeline_id)
                .await?
                .map(|p| p.metadata)
                .unwrap_or_default();
            pending.retain(|(id, before)| {
                let scheduled = starts(&meta, id) > *before;
                if scheduled {
                    out.push(LaneResume {
                        item_id: id.clone(),
                        resumed: true,
                        reason: None,
                    });
                }
                !scheduled
            });
            if pending.is_empty() {
                break;
            }
            if let Some(t) = task.as_ref().filter(|t| t.is_finished()) {
                let _ = t;
                failure = Some("The run ended before the lane was scheduled.".to_owned());
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if let (Some(t), true) = (task, failure.is_some())
            && let Ok(Err(e)) = t.await
        {
            failure = Some(format!("Resume refused: {e}"));
        }
        for (id, _) in pending {
            out.push(LaneResume::refused(
                &id,
                failure.clone().unwrap_or_else(|| {
                    "The lane's next stage was not scheduled in time; check the run status."
                        .to_owned()
                }),
            ));
        }
        Ok(out)
    }

    /// Why a blocked lane cannot go on yet, `None` when its block is cleared.
    #[allow(clippy::unused_async)] // later blocks read the database
    async fn lane_still_blocked(&self, _meta: &Value, _item: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

/// A targeted lane resume as `resume_pipeline` answers it.
fn lane_result(r: &[LaneResume]) -> Result<String> {
    match r.first() {
        Some(LaneResume {
            resumed: true,
            item_id,
            ..
        }) => Ok(format!("Lane {item_id} resumed.")),
        Some(LaneResume {
            reason: Some(why), ..
        }) => Err(invalid(why.clone())),
        _ => Err(invalid("No lane to resume.")),
    }
}
