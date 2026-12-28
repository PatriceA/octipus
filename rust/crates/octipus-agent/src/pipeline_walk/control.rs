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
    Ask, PipelineEffects, PipelineManager, PipelineUpdate, PlanItem, Result, RunConfig, StageSpec,
    WalkState, compile, decision_declined, get_checkpoint, get_nodes, get_pipeline, get_plan_items,
    invalid, lane_of, lane_walks, lock, save_lane, update_pipeline,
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
        // A rewind runs stages again that were signed off for another try.
        update_pipeline(
            db,
            pipeline_id,
            PipelineUpdate {
                drop: &["quotaApproved"],
                ..PipelineUpdate::default()
            },
        )
        .await?;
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
    async fn lane_still_blocked(&self, meta: &Value, item: &str) -> Result<Option<String>> {
        let open = unresolved(&self.db, &named_ids(meta, Some(item))).await?;
        Ok((!open.is_empty()).then(|| unresolved_reason(&open)))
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

// ── recovery records (#27) ───────────────────────────────────────────────

fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The records gating `item` (`None`: the whole run): the coordinator
/// request's, when it is that item's, plus those each lane filed under its
/// item (`laneRecovery`).
fn named_ids(meta: &Value, item: Option<&str>) -> Vec<String> {
    let request = &meta["coordinatorRequest"];
    let mut out = if item.is_none_or(|i| request["itemId"] == i) {
        ids(&request["recoveryRequired"])
    } else {
        Vec::new()
    };
    // ponytail: resolved ids stay filed; readers filter by `reviewed_at`.
    // Prune on resolve if metadata growth ever matters.
    let filed = &meta["laneRecovery"];
    let lists: Vec<&Value> = match item {
        Some(i) => vec![&filed[i]],
        None => filed
            .as_object()
            .map(|m| m.values().collect())
            .unwrap_or_default(),
    };
    for id in lists.into_iter().flat_map(ids) {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Files a lane's recovery records under its item in one statement, so
/// concurrent lanes never overwrite each other's (#27).
pub(super) async fn file_lane_recovery(
    db: &PgPool,
    pipeline_id: &str,
    item: &str,
    records: &[String],
) -> Result<()> {
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{laneRecovery}',
                COALESCE(metadata->'laneRecovery', '{}'::jsonb) || jsonb_build_object($2::text, $3::jsonb)),
                updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .bind(item)
    .bind(json!(records).to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Of the named records, those not reviewed yet.
async fn unresolved(db: &PgPool, named: &[String]) -> Result<Vec<String>> {
    if named.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "SELECT id::text FROM tool_actions WHERE id::text = ANY($1) AND reviewed_at IS NULL
          ORDER BY created_at",
    )
    .bind(named)
    .fetch_all(db)
    .await?)
}

fn unresolved_reason(open: &[String]) -> String {
    format!(
        "Recovery records named by the coordinator request are unresolved: {}. Inspect their external effects, resolve each by id, then resume.",
        open.join(", ")
    )
}

/// Every record a lane filed (#27): only `resolve_tool_action` reviews
/// them, never a whole-run resume review.
pub(super) fn lane_filed_ids(meta: &Value) -> Vec<String> {
    meta["laneRecovery"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(ids)
        .collect()
}

/// Lanes whose filed recovery records are unresolved, with the reason.
pub(super) async fn lane_recovery_blocks(
    db: &PgPool,
    pipeline_id: &str,
) -> Result<std::collections::HashMap<String, String>> {
    let meta = get_pipeline(db, pipeline_id)
        .await?
        .map(|p| p.metadata)
        .unwrap_or_default();
    let mut out = std::collections::HashMap::new();
    for item in meta["laneRecovery"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
    {
        let open = unresolved(db, &named_ids(&meta, Some(item))).await?;
        if !open.is_empty() {
            out.insert(item.clone(), unresolved_reason(&open));
        }
    }
    Ok(out)
}

/// A resume refuses while a record the coordinator request names is
/// unresolved. A lane's filed records (#27) gate only that lane: the walk
/// keeps it blocked (`lane_recovery_blocks`) while its siblings go on.
pub(super) async fn refuse_unresolved_recovery(
    db: &PgPool,
    pipeline_id: &str,
    meta: &Value,
) -> Result<()> {
    let request = &meta["coordinatorRequest"];
    let lane_filed = request["itemId"]
        .as_str()
        .is_some_and(|i| meta["laneRecovery"].get(i).is_some());
    let named = if lane_filed {
        Vec::new()
    } else {
        ids(&request["recoveryRequired"])
    };
    let open = unresolved(db, &named).await?;
    if open.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!(
            "Pipeline {pipeline_id} cannot resume yet. {}",
            unresolved_reason(&open)
        )))
    }
}

/// id, tool, tool name, status, node key, attempt, created at, reviewed.
type RecordRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    bool,
);

/// `inspect_uncertain_actions` for a run's coordinator (#27): the run's own
/// unreviewed `started`/`uncertain` actions plus every record its
/// coordinator request names, whichever stage agent ran them.
///
/// # Errors
/// Database failures, or the run is unknown.
pub async fn recovery_records(db: &PgPool, pipeline_id: &str) -> Result<Vec<Value>> {
    let p = get_pipeline(db, pipeline_id)
        .await?
        .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
    let named = named_ids(&p.metadata, None);
    let rows: Vec<RecordRow> =
        sqlx::query_as(
            "SELECT id::text, tool_id, tool_name, status, node_key, attempt_id,
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                    reviewed_at IS NOT NULL
               FROM tool_actions
              WHERE id::text = ANY($2)
                 OR (pipeline_id = $1 AND reviewed_at IS NULL AND status IN ('started', 'uncertain'))
              ORDER BY created_at, id",
        )
        .bind(pipeline_id)
        .bind(&named)
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, tool, name, status, node, attempt, at, reviewed)| {
            json!({ "id": id, "toolId": tool, "toolName": name, "status": status,
                "nodeKey": node, "attemptId": attempt, "createdAt": at, "resolved": reviewed,
                "named": named.contains(&id) })
        })
        .collect())
}

/// `resolve_tool_action` for a run's coordinator (#27): marks one record of
/// this run reviewed; once every named record is, the coordinator request
/// is cleared. `false` when the record is not this run's or already
/// resolved.
///
/// # Errors
/// Database failures, or the run is unknown.
pub async fn resolve_recovery(
    db: &PgPool,
    pipeline_id: &str,
    record_id: &str,
    resolved_by: &str,
) -> Result<bool> {
    let p = get_pipeline(db, pipeline_id)
        .await?
        .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
    let named = named_ids(&p.metadata, None);
    let updated = sqlx::query(
        "UPDATE tool_actions SET reviewed_at = now(), review_id = $3
          WHERE id::text = $2 AND reviewed_at IS NULL AND (pipeline_id = $1 OR id::text = ANY($4))",
    )
    .bind(pipeline_id)
    .bind(record_id)
    .bind(format!("coordinator:{resolved_by}"))
    .bind(&named)
    .execute(db)
    .await?
    .rows_affected()
        > 0;
    let request = ids(&p.metadata["coordinatorRequest"]["recoveryRequired"]);
    if updated && !request.is_empty() && unresolved(db, &request).await?.is_empty() {
        sqlx::query(
            "UPDATE pipelines SET metadata = metadata - 'coordinatorRequest', updated_at = now()
              WHERE id = $1::uuid",
        )
        .bind(pipeline_id)
        .execute(db)
        .await?;
    }
    Ok(updated)
}

// ── decisions (#8, #49) ──────────────────────────────────────────────────

/// What showing a saved decision again did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionPrompt {
    /// The decision item.
    pub item_id: String,
    /// The prompt is still open on the live walk; nothing new was shown.
    pub already_open: bool,
    /// The answer was recorded.
    pub answered: bool,
    /// What the answer unblocked (the run or the item's lane), if anything.
    pub unblocked: Option<String>,
}

/// Keep `record` under `openDecisions[item]`, atomically (lanes write
/// concurrently).
pub(super) async fn record_open_decision(
    db: &PgPool,
    pipeline_id: &str,
    item: &str,
    record: &Value,
) -> Result<(ItemText, Value)> {
    let asked = item_text(db, item).await?;
    // #9: the prompt is bound to this revision; an answer settles only
    // while the item still has it.
    let mut record = record.clone();
    if let Some((_, revision)) = &asked {
        record["itemRevision"] = json!(revision);
    }
    let shown = record.clone();
    let (db, pipeline_id, item, record) = (
        db.clone(),
        pipeline_id.to_owned(),
        item.to_owned(),
        record.to_string(),
    );
    // Let the work-plan transaction finish if the walker is cancelled.
    tokio::spawn(async move {
        let mut tx = db.begin().await?;
        sqlx::query(
            "UPDATE pipelines SET updated_at = now(), metadata = jsonb_set(
                jsonb_set(COALESCE(metadata, '{}'::jsonb), '{openDecisions}',
                  CASE WHEN jsonb_typeof(metadata->'openDecisions') = 'object' THEN metadata->'openDecisions' ELSE '{}'::jsonb END),
                ARRAY['openDecisions', $2], $3::jsonb) || jsonb_build_object('pendingDecision', $3::jsonb)
              WHERE id = $1::uuid",
        )
        .bind(&pipeline_id)
        .bind(item)
        .bind(record)
        .execute(&mut *tx)
        .await?;
        crate::work_plan::sync_work_plan(&mut tx, &pipeline_id).await?;
        tx.commit().await?;
        Ok::<(), super::PipelineError>(())
    })
    .await
    .map_err(|e| invalid(format!("decision update task failed: {e}")))??;
    Ok((asked, shown))
}

/// A run's unanswered decisions: `openDecisions`, plus a `pendingDecision`
/// written before that map existed.
#[must_use]
pub fn open_decisions(meta: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = meta["openDecisions"]
        .as_object()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    let pending = &meta["pendingDecision"];
    if pending.is_object() && !out.iter().any(|d| d["itemId"] == pending["itemId"]) {
        out.push(pending.clone());
    }
    out
}

fn pick_decision(meta: &Value, item: Option<&str>) -> Result<Value> {
    let open = open_decisions(meta);
    let found: Vec<&Value> = open
        .iter()
        .filter(|d| {
            item.is_none_or(|i| {
                d["itemId"]
                    .as_str()
                    .is_some_and(|id| id == i || id.starts_with(i))
            })
        })
        .collect();
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(invalid(match item {
            Some(i) => format!("No open decision on plan item {i}."),
            None => "This pipeline has no open decision.".to_owned(),
        })),
        many => Err(invalid(format!(
            "Several decisions are open; name the item: {}.",
            many.iter()
                .filter_map(|d| d["itemId"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

impl<E: PipelineEffects + 'static> PipelineManager<E> {
    /// Show a saved decision again (#8), whatever the run's status and
    /// without a stage visit or attempt: the question is asked as it was
    /// recorded, and an answer is recorded as the user's decision
    /// ([`Self::answer_decision`]). A prompt the live walk still holds open
    /// is not asked twice.
    ///
    /// # Errors
    /// No such open decision, or database failures.
    pub async fn present_decision(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        item: Option<&str>,
    ) -> Result<DecisionPrompt> {
        let db = &self.db;
        let p = get_pipeline(db, pipeline_id)
            .await?
            .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
        let record = pick_decision(&p.metadata, item)?;
        let item_id = record["itemId"].as_str().unwrap_or_default().to_owned();
        let live = lock(&self.walking).contains(pipeline_id);
        if live
            && p.status == "awaiting_approval"
            && p.metadata["pendingDecision"]["itemId"] == item_id.as_str()
        {
            return Ok(DecisionPrompt {
                item_id,
                already_open: true,
                answered: false,
                unblocked: None,
            });
        }
        let node = get_nodes(db, pipeline_id)
            .await?
            .into_iter()
            .find(|n| record["nodeKey"] == n.node_key.as_str())
            .map_or_else(|| "Decision".to_owned(), |n| n.name);
        let title = get_plan_items(db, pipeline_id)
            .await?
            .into_iter()
            .find(|i| i.id == item_id)
            .map_or_else(|| item_id.clone(), |i| i.title);
        let options: Option<Vec<String>> = record["options"].as_array().map(|o| {
            o.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        let has_options = options.as_ref().is_some_and(|o| !o.is_empty());
        let answer = self
            .effects
            .ask(
                pipeline_id,
                Ask::Decision {
                    node,
                    title: format!("User decision required before this item can proceed: {title}"),
                    question: record["question"].as_str().unwrap_or_default().to_owned(),
                    options,
                },
            )
            .await;
        if !lock(&self.walking).contains(pipeline_id) {
            // The approval channel marks a prompting run as waiting; a run
            // no walk holds keeps the status it had.
            sqlx::query(
                "UPDATE pipelines SET status = $2::pipeline_status, summary = $3
                  WHERE id = $1::uuid AND status IN ('running', 'awaiting_approval')",
            )
            .bind(pipeline_id)
            .bind(&p.status)
            .bind(&p.summary)
            .execute(db)
            .await?;
        }
        if decision_declined(answer.approved, answer.response.as_deref(), has_options) {
            return Ok(DecisionPrompt {
                item_id,
                already_open: false,
                answered: false,
                unblocked: None,
            });
        }
        let response = answer.response.unwrap_or_default();
        self.settle_answer(
            cfg,
            pipeline_id,
            specs,
            &item_id,
            &response,
            &cfg.user_id,
            Some(&record),
        )
        .await
    }

    /// Record the user's answer to an open decision (#8, #49), whatever the
    /// run's status: it joins `userDecisions` (the stage that asked reuses
    /// it), and the open prompt is withdrawn.
    ///
    /// # Errors
    /// No such open decision, a settled decision item, or database
    /// failures.
    pub async fn answer_decision(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        item: &str,
        response: &str,
        decided_by: &str,
    ) -> Result<DecisionPrompt> {
        self.settle_answer(cfg, pipeline_id, specs, item, response, decided_by, None)
            .await
    }

    /// [`Self::answer_decision`]; `shown` is the prompt as the user saw it
    /// (#9): the answer settles only while that same prompt is open.
    #[allow(clippy::too_many_arguments)]
    async fn settle_answer(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        item: &str,
        response: &str,
        decided_by: &str,
        shown: Option<&Value>,
    ) -> Result<DecisionPrompt> {
        let db = &self.db;
        let p = get_pipeline(db, pipeline_id)
            .await?
            .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
        let item_id = pick_decision(&p.metadata, Some(item))?["itemId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let items = get_plan_items(db, pipeline_id).await?;
        if let Some(why) = items.iter().find(|i| i.id == item_id).and_then(settled) {
            return Err(invalid(why));
        }
        // #9: the run row is locked and the prompt read again, and the item
        // is share-locked while its revision is compared, so an edit lands
        // either before (the answer is refused) or after the answer.
        let mut tx = db.begin().await?;
        let meta: Option<String> = sqlx::query_scalar(
            "SELECT COALESCE(metadata, '{}'::jsonb)::text FROM pipelines WHERE id = $1::uuid FOR UPDATE",
        )
        .bind(pipeline_id)
        .fetch_optional(&mut *tx)
        .await?;
        let meta: Value = meta
            .and_then(|m| serde_json::from_str(&m).ok())
            .unwrap_or_default();
        let record = pick_decision(&meta, Some(&item_id))
            .map_err(|_| invalid(format!("The decision on {item_id} was already answered.")))?;
        // #9: a prompt replaced while the user answered the one shown.
        if shown.is_some_and(|shown| {
            crate::pipeline_stops::PROMPT_IDENTITY
                .iter()
                .any(|k| shown.get(*k) != record.get(*k))
        }) {
            return Err(invalid(format!(
                "The decision on {item_id} was replaced by a newer question after this one was shown. Answer the current question."
            )));
        }
        let skipped = crate::pipeline_stops::skip_queued(&meta, &record);
        if skipped
            || !crate::pipeline_stops::decision_item_current(&mut tx, pipeline_id, &record).await?
        {
            // A live walk withdraws its own prompt and reruns the stage.
            if !lock(&self.walking).contains(pipeline_id) {
                sqlx::query(
                    "UPDATE pipelines SET updated_at = now(),
                        metadata = (CASE WHEN metadata->'pendingDecision'->>'itemId' = $2
                                         THEN metadata - 'pendingDecision' ELSE metadata END)
                                   #- ARRAY['openDecisions', $2]
                      WHERE id = $1::uuid",
                )
                .bind(pipeline_id)
                .bind(&item_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
            let why = if skipped {
                "a queued plan edit skips the item"
            } else {
                "the item, or the item waiting on it, changed after the question was asked"
            };
            return Err(invalid(format!(
                "The decision on {item_id} was withdrawn: {why}. Resume the run so the stage re-reads it."
            )));
        }
        let decision = json!({
            "itemId": item_id,
            "blockedItemId": record["blockedItemId"],
            "nodeKey": record["nodeKey"],
            "attemptId": record["attemptId"],
            "question": record["question"],
            "response": response,
            "decidedBy": decided_by,
            "decidedAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        });
        let recorded: Option<String> = sqlx::query_scalar(
            "UPDATE pipelines SET updated_at = now(), metadata = jsonb_set(
                (CASE WHEN metadata->'pendingDecision'->>'itemId' = $2 THEN metadata - 'pendingDecision' ELSE metadata END)
                  #- ARRAY['openDecisions', $2],
                '{userDecisions}',
                (CASE WHEN jsonb_typeof(metadata->'userDecisions') = 'array' THEN metadata->'userDecisions' ELSE '[]'::jsonb END)
                  || jsonb_build_array($3::jsonb))
              WHERE id = $1::uuid AND (metadata->'openDecisions' ? $2 OR metadata->'pendingDecision'->>'itemId' = $2)
              RETURNING id::text",
        )
        .bind(pipeline_id)
        .bind(&item_id)
        .bind(decision.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if recorded.is_none() {
            return Err(invalid(format!(
                "The decision on {item_id} was already answered."
            )));
        }
        tx.commit().await?;
        store_answer(db, &item_id, &decision).await?;
        let unblocked = self
            .unblock_after_answer(cfg, pipeline_id, specs, &record, &p)
            .await?;
        Ok(DecisionPrompt {
            item_id,
            already_open: false,
            answered: true,
            unblocked,
        })
    }

    /// #49: the answer clears the block it was asked for. A lane blocked on
    /// it is resumed ([`Self::resume_lanes`]); a run paused on it resumes.
    /// `None` when nothing waited on the answer (a live walk picks it up).
    async fn unblock_after_answer(
        self: &Arc<Self>,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        record: &Value,
        before: &super::PipelineRow,
    ) -> Result<Option<String>> {
        let blocked = record["blockedItemId"]
            .as_str()
            .or_else(|| record["itemId"].as_str())
            .unwrap_or_default()
            .to_owned();
        if !blocked.is_empty() && lane_of(&self.db, &blocked).await?["state"] == "blocked" {
            let report = self
                .resume_lanes(cfg, pipeline_id, specs, std::slice::from_ref(&blocked))
                .await?;
            return Ok(report.first().map(|r| match (&r.reason, r.resumed) {
                (_, true) => format!("Lane {} resumed.", r.item_id),
                (Some(why), false) => format!("Lane {} not resumed: {why}", r.item_id),
                (None, false) => format!("Lane {} not resumed.", r.item_id),
            }));
        }
        let item = record["itemId"].as_str().unwrap_or_default();
        // A serial run paused on this decision still holds it as pending.
        let waited = before.status == "paused"
            && !item.is_empty()
            && before.metadata["pendingDecision"]["itemId"] == item;
        if !waited || lock(&self.walking).contains(pipeline_id) {
            return Ok(None);
        }
        Ok(Some(
            match self.resume_scheduled(cfg, pipeline_id, specs).await {
                Ok(m) => m,
                Err(e) => format!("Run not resumed: {e}"),
            },
        ))
    }
}

// ── withdrawing an open decision (#9) ────────────────────────────────────

/// Why an open decision prompt was withdrawn.
pub(super) enum Withdrawal {
    /// The item the stage works on was skipped.
    BlockedSkipped,
    /// The decision item itself was settled (done or skipped).
    Settled(String),
    /// The decision item's title, detail or acceptance changed.
    Edited,
}

/// A decision item's status and the revision of its text as the person
/// answering sees it (title, detail, acceptance).
pub(super) type ItemText = Option<(String, String)>;

async fn item_text(db: &PgPool, item: &str) -> Result<ItemText> {
    // Same revision expression as `pipeline_stops::decision_item_current`.
    Ok(sqlx::query_as(
        "SELECT status::text, md5(concat_ws(chr(31), title, detail, acceptance::text))
           FROM plan_items WHERE id = $1::uuid",
    )
    .bind(item)
    .fetch_optional(db)
    .await?)
}

/// Resolves once the user edited or skipped the item a decision prompt is
/// about (or the item the stage works on), applying queued plan edits at
/// once instead of at the next stage boundary. Never resolves otherwise.
pub(super) async fn decision_withdrawn(
    db: &PgPool,
    pipeline_id: &str,
    target: &str,
    blocked: Option<&str>,
    asked: &ItemText,
) -> Result<Withdrawal> {
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(why) = withdrawal_now(db, pipeline_id, target, blocked, asked).await? {
            return Ok(why);
        }
    }
}

/// One look for [`decision_withdrawn`]: queued plan edits are applied
/// first, then the items are compared with the prompt as it was asked.
pub(super) async fn withdrawal_now(
    db: &PgPool,
    pipeline_id: &str,
    target: &str,
    blocked: Option<&str>,
    asked: &ItemText,
) -> Result<Option<Withdrawal>> {
    let queued = get_pipeline(db, pipeline_id)
        .await?
        .is_some_and(|p| super::truthy(p.metadata.get("pendingItemEdits").unwrap_or(&Value::Null)));
    if queued {
        Box::pin(super::apply_item_edits(db, pipeline_id))
            .await
            .map_err(invalid)?;
    }
    if let Some(b) = blocked
        && super::item_status(db, b).await? == "skipped"
    {
        return Ok(Some(Withdrawal::BlockedSkipped));
    }
    let now = item_text(db, target).await?;
    Ok(match (&now, asked) {
        (None, _) => Some(Withdrawal::Settled("deleted".to_owned())),
        (Some((status, _)), _) if matches!(status.as_str(), "done" | "skipped") => {
            Some(Withdrawal::Settled(status.clone()))
        }
        (Some((_, text)), Some((_, before))) if text != before => Some(Withdrawal::Edited),
        _ => None,
    })
}

/// The prompt leaves the run (`pendingDecision`, `openDecisions[target]`,
/// the approval channel's `pendingApproval`), the run stops waiting, and
/// the stage goes on: back to the loop head when its own item was skipped,
/// else a rerun told why the question is gone.
pub(super) async fn withdraw_decision(
    db: &PgPool,
    pipeline_id: &str,
    target: &str,
    why: Withdrawal,
    spec: &StageSpec,
) -> Result<super::After> {
    sqlx::query(
        "UPDATE pipelines SET updated_at = now(),
            status = CASE WHEN status = 'awaiting_approval' THEN 'running'::pipeline_status ELSE status END,
            metadata = ((CASE WHEN metadata->'pendingDecision'->>'itemId' = $2
                              THEN metadata - 'pendingDecision' - 'pendingApproval' ELSE metadata END)
                        #- ARRAY['openDecisions', $2])
          WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .bind(target)
    .execute(db)
    .await?;
    Ok(match why {
        Withdrawal::BlockedSkipped => super::After::Visit(super::StepVisit::Again),
        Withdrawal::Settled(status) => super::After::Rerun(
            format!(
                "\n\nDECISION WITHDRAWN: the user {status} plan item {target}, so its question no longer applies. Continue without it and do not ask it again."
            ),
            spec.produces_artifacts,
        ),
        Withdrawal::Edited => super::After::Rerun(
            format!(
                "\n\nDECISION WITHDRAWN: the user edited plan item {target} while its question was open. Re-read the item; raise blockedOnDecision again only if the edited item still needs a user choice."
            ),
            spec.produces_artifacts,
        ),
    })
}

/// #91: take the open decisions `gone` names out of a run's metadata;
/// `true` when there was one.
fn drop_decisions(meta: &mut Value, gone: impl Fn(&Value) -> bool) -> bool {
    let mut dropped = false;
    if let Some(open) = meta.get_mut("openDecisions").and_then(Value::as_object_mut) {
        let before = open.len();
        open.retain(|_, d| !gone(d));
        dropped = open.len() < before;
    }
    if meta["pendingDecision"].is_object() && gone(&meta["pendingDecision"]) {
        if let Some(m) = meta.as_object_mut() {
            m.remove("pendingDecision");
        }
        dropped = true;
    }
    dropped
}

/// #91: drop the run's open decisions `gone` names. The user settled them
/// without an answer, such as with a plan edit and a resume; left recorded,
/// they would keep refusing the item's outward actions. Only for decisions
/// no prompt is waiting on: [`withdraw_decision`] ends a live one.
pub(super) async fn drop_open_decisions(
    db: &PgPool,
    pipeline_id: &str,
    gone: impl Fn(&Value) -> bool + Send + Sync + 'static,
) -> Result<()> {
    let (db, id) = (db.clone(), pipeline_id.to_owned());
    super::undisturbed(async move { drop_open_decisions_tx(&db, &id, gone).await }).await
}

async fn drop_open_decisions_tx(
    db: &PgPool,
    pipeline_id: &str,
    gone: impl Fn(&Value) -> bool + Send,
) -> Result<()> {
    let mut tx = db.begin().await?;
    let meta: Option<String> = sqlx::query_scalar(
        "SELECT metadata::text FROM pipelines
          WHERE id = $1::uuid AND metadata ?| ARRAY['openDecisions', 'pendingDecision'] FOR UPDATE",
    )
    .bind(pipeline_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut meta) = meta.and_then(|m| serde_json::from_str::<Value>(&m).ok()) else {
        return Ok(());
    };
    if drop_decisions(&mut meta, gone) {
        sqlx::query(
            "UPDATE pipelines SET metadata = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(pipeline_id)
        .bind(meta.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// #91: drop the decisions nobody waits on any more: the item that asked is
/// done or skipped, or the item asked about was skipped. An asking item in
/// `live` may still be showing its prompt and is left alone.
pub(super) async fn drop_settled_decisions(
    db: &PgPool,
    pipeline_id: &str,
    items: &[super::PlanItem],
    live: &[&str],
) -> Result<()> {
    let items: Vec<(String, String)> = items
        .iter()
        .map(|i| (i.id.clone(), i.status.clone()))
        .collect();
    let live: Vec<String> = live.iter().map(|l| (*l).to_owned()).collect();
    let is = move |id: &Value, statuses: &[&str]| {
        items
            .iter()
            .any(|(item, status)| id == item.as_str() && statuses.contains(&status.as_str()))
    };
    drop_open_decisions(db, pipeline_id, move |d| {
        let asking = if d["blockedItemId"].is_string() {
            &d["blockedItemId"]
        } else {
            &d["itemId"]
        };
        !live.iter().any(|l| asking == l.as_str())
            && (is(asking, &["done", "skipped"]) || is(&d["itemId"], &["skipped"]))
    })
    .await
}

/// #11: a decision's answer (options or free text) is kept on its item,
/// as `plan_items.lane.decision`.
pub(super) async fn store_answer(db: &PgPool, item: &str, decision: &Value) -> Result<()> {
    let keep = json!({
        "question": decision["question"],
        "response": decision["response"],
        "decidedBy": decision["decidedBy"],
        "decidedAt": decision["decidedAt"],
    });
    save_lane(db, item, json!({ "decision": keep })).await
}
