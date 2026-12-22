//! Known issue #37: the coordinator can accept the verdict a read-only stage
//! returned before its write was flagged, and the walk advances on it
//! without running the stage again (which would rewrite the same files).

use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    PipelineEffects, PipelineManager, PipelineUpdate, Result, StageCounters, StageResult,
    get_pipeline, strip_pipeline_control_blocks, update_pipeline,
};

/// Accept the retained report of the run's flagged read-only stage: the
/// next visit of that stage for that item takes it as the stage's reply.
/// `false` when nothing is flagged.
///
/// # Errors
/// A database failure.
pub async fn accept_retained_verdict(db: &PgPool, pipeline_id: &str, actor: &str) -> Result<bool> {
    let Some(p) = get_pipeline(db, pipeline_id).await? else {
        return Ok(false);
    };
    let flagged = &p.metadata["readOnlyViolation"];
    if flagged["report"].as_str().is_none() {
        return Ok(false);
    }
    let accepted = json!({ "nodeKey": flagged["nodeKey"], "itemId": flagged["itemId"],
        "attemptId": flagged["attemptId"], "report": flagged["report"], "reason": flagged["reason"],
        "acceptedBy": actor, "at": super::now_iso() });
    update_pipeline(
        db,
        pipeline_id,
        PipelineUpdate {
            merge: Some(json!({ "retainedVerdict": accepted })),
            drop: &["readOnlyViolation"],
            ..PipelineUpdate::default()
        },
    )
    .await?;
    Ok(true)
}

impl<E: PipelineEffects> PipelineManager<E> {
    /// The accepted retained reply for this stage and item, taken once.
    pub(super) async fn take_retained(
        &self,
        pipeline_id: &str,
        node_key: &str,
        item_id: Option<&str>,
    ) -> Result<Option<StageResult>> {
        let Some(p) = get_pipeline(&self.db, pipeline_id).await? else {
            return Ok(None);
        };
        let r = &p.metadata["retainedVerdict"];
        if r["nodeKey"].as_str() != Some(node_key)
            || r["itemId"] != item_id.map_or(Value::Null, |i| json!(i))
        {
            return Ok(None);
        }
        let report = r["report"].as_str().unwrap_or_default().to_owned();
        update_pipeline(
            &self.db,
            pipeline_id,
            PipelineUpdate {
                merge: Some(json!({ "lastRetainedVerdict": r })),
                drop: &["retainedVerdict"],
                ..PipelineUpdate::default()
            },
        )
        .await?;
        Ok(Some(StageResult::Reply {
            output: strip_pipeline_control_blocks(&report),
            raw: report,
            tokens: 0,
            counters: StageCounters::default(),
        }))
    }
}
