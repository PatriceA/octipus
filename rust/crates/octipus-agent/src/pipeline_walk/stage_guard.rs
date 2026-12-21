//! Known issue #15: a stage that did no work is not completed. A coding
//! stage whose worker ran no model turn is re-dispatched once, then only
//! its item pauses; a later stage that finds nothing to test sends the item
//! back to the stage that produces it instead of retrying itself.

use serde_json::{Value, json};

use super::{
    After, NodeRow, NodeUpdate, PipelineEffects, PipelineManager, PipelineUpdate, Result, Run,
    StageCounters, StageSpec, StepVisit, Verdict, WalkState, get_pipeline, update_node,
    update_pipeline,
};

/// How often one item may be sent back for having nothing to test.
const NOTHING_TO_TEST_SENDS: u64 = 2;

static NOTHING: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)nothing to (test|review|validate|verify)|implementation (is )?(still )?(absent|missing|not (present|found))|no (implementation|changes) (to|were) (test|review|found)",
    )
    .ok()
});

/// The worker ran no model turn: its usage says so (`model_calls == 0`), or
/// it reports its calls and spent no tokens. `None` = the effect does not
/// report calls.
#[must_use]
pub fn ran_no_turn(tokens: i64, counters: &StageCounters) -> bool {
    counters.model_calls == Some(0) || (counters.model_calls.is_some() && tokens <= 0)
}

impl<E: PipelineEffects> PipelineManager<E> {
    /// `Some` when this reply must not complete the stage.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn work_guard(
        &self,
        run: &Run<'_>,
        s: &mut WalkState,
        node: &NodeRow,
        spec: &StageSpec,
        item_id: Option<&str>,
        raw: &str,
        tokens: i64,
        counters: &StageCounters,
        redispatched: &mut bool,
        lane: bool,
    ) -> Result<Option<After>> {
        let db = &self.db;
        if spec.produces_artifacts && ran_no_turn(tokens, counters) {
            if !*redispatched {
                *redispatched = true;
                return Ok(Some(After::Rerun(
                    "\n\nTHE PREVIOUS RUN OF THIS STAGE ENDED WITHOUT A MODEL TURN (0 tokens). Do the stage's work now.".to_owned(),
                    false,
                )));
            }
            let reason = format!(
                "Stage \"{}\" ran no model turn twice (0 tokens); the item paused, other items continue.",
                node.name
            );
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    status: Some("pending"),
                    output: Some(Some(raw)),
                    error: Some(Some(&reason)),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            update_pipeline(
                db,
                &run.id,
                PipelineUpdate {
                    status: (!lane).then_some("paused"),
                    summary: (!lane).then_some(reason.as_str()),
                    merge: Some(
                        json!({ "idleStage": { "nodeKey": node.node_key, "itemId": item_id,
                        "output": raw, "reason": reason } }),
                    ),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
            return Ok(Some(After::Visit(StepVisit::Blocked(reason))));
        }
        let Some(item) = item_id else {
            return Ok(None);
        };
        if spec.produces_artifacts
            || spec.produces_plan
            || !NOTHING.as_ref().is_some_and(|re| re.is_match(raw))
        {
            return Ok(None);
        }
        // The nearest earlier stage of the loop that produces the work.
        let producer = run
            .graph
            .nodes
            .iter()
            .take_while(|n| n.key != node.node_key)
            .filter(|n| n.parent_key.is_some())
            .filter(|n| {
                run.spec(n).is_some_and(|sp| {
                    sp.produces_artifacts || sp.stage.name.to_lowercase().starts_with("implement")
                })
            })
            .last()
            .map(|n| n.key.clone());
        let Some(to) = producer else {
            return Ok(None);
        };
        let p = get_pipeline(db, &run.id).await?;
        let sent = p
            .as_ref()
            .and_then(|p| p.metadata["nothingToTest"][item].as_u64())
            .unwrap_or(0);
        if sent >= NOTHING_TO_TEST_SENDS {
            return Ok(None);
        }
        let mut map = p
            .as_ref()
            .and_then(|p| p.metadata["nothingToTest"].as_object().cloned())
            .unwrap_or_default();
        map.insert(item.to_owned(), json!(sent + 1));
        update_pipeline(
            db,
            &run.id,
            PipelineUpdate {
                merge: Some(json!({ "nothingToTest": Value::Object(map) })),
                ..PipelineUpdate::default()
            },
        )
        .await?;
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("pending"),
                output: Some(Some(raw)),
                ..NodeUpdate::default()
            },
        )
        .await?;
        s.pending_feedback.insert(
            to.clone(),
            Verdict {
                passed: false,
                issues: vec![format!(
                    "\"{}\" found nothing to test: {}",
                    node.name,
                    crate::text::js_tail(raw, 1500)
                )],
                feedback: "The item's work is not in the workspace. Implement it now.".to_owned(),
                ..Verdict::default()
            },
        );
        Ok(Some(After::Visit(StepVisit::Goto(to))))
    }
}
