//! The visible work plan as a running pipeline mirrors it
//! (`src/shared/work-plan.ts` `reviseWorkPlan` and
//! `src/db/repositories/pipeline-work-plan.ts` `projectPipelinePlan`).
//!
//! Only the projection path is ported here (what plan-item writes need):
//! coordinator patches, feedback and the terminal formatter stay with the
//! rest of item 3b-3.
//!
//! Stored state is read the way `workPlanStateSchema.parse` reads it: unknown
//! keys are dropped, `kind` defaults to `execution`, `evidence` to `""`, and
//! an unknown status fails. Length limits of stored plans are not re-checked
//! (ponytail: every writer of `sessions.metadata.workPlan` validates them;
//! add the checks when a non-validating writer appears).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::text::js_slice;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub title: String,
    pub status: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Working,
    Done,
    Blocked,
    Skipped,
}

impl StepStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_snapshot: Option<Snapshot>,
    pub id: String,
    pub title: String,
    pub status: StepStatus,
    #[serde(default)]
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanKind {
    #[default]
    Execution,
    Proposal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackStatus {
    Pending,
    Applied,
    NeedsClarification,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanFeedback {
    pub id: String,
    pub text: String,
    pub created_at: String,
    pub status: FeedbackStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// `z.number()`: any number, kept as stored.
    pub revision: serde_json::Number,
    pub summary: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkPlan {
    pub id: String,
    pub revision: u64,
    #[serde(default)]
    pub kind: PlanKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_pipeline_id: Option<String>,
    pub title: String,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    pub steps: Vec<PlanStep>,
    pub updated_at: String,
    pub feedback: Vec<PlanFeedback>,
    pub history: Vec<HistoryEntry>,
}

impl WorkPlan {
    fn has_pending_feedback(&self) -> bool {
        self.feedback
            .iter()
            .any(|f| f.status == FeedbackStatus::Pending)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WorkPlanState {
    pub revision: u64,
    pub current: Option<WorkPlan>,
    pub previous: Vec<WorkPlan>,
}

impl WorkPlanState {
    /// `workPlanStateSchema.parse(session.metadata.workPlan)`, or
    /// `emptyWorkPlan()` when the key is absent.
    ///
    /// # Errors
    /// The stored value is not a work plan state (Node's parse throws).
    pub fn from_stored(v: Option<&Value>) -> Result<Self, String> {
        v.map_or_else(
            || Ok(Self::default()),
            |v| Self::deserialize(v).map_err(|e| format!("Invalid stored work plan: {e}")),
        )
    }
}

/// The pipeline fields the projection reads.
#[derive(Debug, Clone)]
pub struct PipelineView {
    pub id: String,
    pub status: String,
    pub title: String,
    pub description: Option<String>,
    pub summary: Option<String>,
    /// `createdAt` as JavaScript holds it: whole milliseconds.
    pub created_at_ms: i64,
    pub metadata: Value,
}

/// The plan-item fields the projection reads.
#[derive(Debug, Clone)]
pub struct PlanItemView {
    pub id: String,
    pub title: String,
    pub detail: Option<String>,
    pub status: String,
    pub result: Option<String>,
}

fn last<T: Clone>(list: &[T], n: usize) -> Vec<T> {
    list[list.len().saturating_sub(n)..].to_vec()
}

fn stopped(pipeline: &PipelineView) -> bool {
    matches!(pipeline.status.as_str(), "failed" | "paused" | "stopped")
}

fn item_status(pipeline: &PipelineView, item: &PlanItemView) -> Result<StepStatus, String> {
    Ok(match item.status.as_str() {
        "running" if stopped(pipeline) => StepStatus::Blocked,
        "running" => StepStatus::Working,
        "failed" => StepStatus::Blocked,
        "pending" => StepStatus::Pending,
        "done" => StepStatus::Done,
        "skipped" => StepStatus::Skipped,
        other => return Err(format!("Invalid step status: {other}")),
    })
}

/// JavaScript's `${v}` for the JSON values a pending edit can carry.
fn template(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => octipus_models::js::stringify(other),
    }
}

/// The `pendingItemEdits` entry that queues `item` for skipping.
fn queued<'a>(pipeline: &'a PipelineView, item: &PlanItemView) -> Option<&'a Value> {
    pipeline
        .metadata
        .get("pendingItemEdits")
        .and_then(Value::as_array)?
        .iter()
        .find(|edit| {
            edit.get("skip")
                .and_then(Value::as_array)
                .is_some_and(|skip| skip.iter().any(|id| id.as_str() == Some(&item.id)))
        })
}

fn trimmed(field: &str, s: &str, max: usize) -> Result<String, String> {
    let t = octipus_models::js::trim(s);
    if t.is_empty() || t.encode_utf16().count() > max {
        return Err(format!("Invalid work plan {field}"));
    }
    Ok(t.to_owned())
}

/// Mirror pipeline progress while this pipeline owns the visible plan.
/// `None` = unchanged (Node returns the same state object). `now` is the
/// ISO time stamped on the revision.
///
/// # Errors
/// What `planUpdateSchema.parse` rejects (a blank title, duplicate step ids).
#[allow(clippy::too_many_lines)] // one port of one Node function
pub fn project_pipeline_plan(
    state: &WorkPlanState,
    pipeline: &PipelineView,
    items: &[PlanItemView],
    previous_pipeline: Option<&PipelineView>,
    now: &str,
) -> Result<Option<WorkPlanState>, String> {
    let current = state.current.as_ref();
    let source = current
        .and_then(|c| c.source_pipeline_id.as_deref())
        .filter(|s| !s.is_empty());
    let replacing =
        current.is_some_and(|c| c.source_pipeline_id.as_deref() != Some(pipeline.id.as_str()));
    let linked = current.is_some_and(|c| {
        source.is_none()
            && pipeline.metadata.get("workPlanId").and_then(Value::as_str) == Some(c.id.as_str())
    });
    if replacing && !linked {
        let handed_over = source.is_some_and(|src| {
            previous_pipeline.is_some_and(|p| {
                p.id == src
                    && matches!(p.status.as_str(), "completed" | "failed")
                    && pipeline.created_at_ms > p.created_at_ms
            })
        }) && !current.is_some_and(WorkPlan::has_pending_feedback);
        if !handed_over {
            return Ok(None);
        }
    }
    if items.is_empty() {
        return Ok(match current {
            Some(c) if !replacing => {
                let mut previous = state.previous.clone();
                previous.push(c.clone());
                Some(WorkPlanState {
                    revision: state.revision + 1,
                    current: None,
                    previous: last(&previous, 20),
                })
            }
            _ => None,
        });
    }

    let in_place = current.is_some() && (linked || !replacing);
    let shown = if items.len() > 20 { 19 } else { 20 };
    let mut used: Vec<String> = Vec::new();
    let mut steps = Vec::new();
    for item in items.iter().take(shown) {
        let title_240 = js_slice(&item.title, 0, 240);
        let steps_of = current.map_or(&[][..], |c| c.steps.as_slice());
        let previous = steps_of
            .iter()
            .find(|s| s.pipeline_item_id.as_deref() == Some(item.id.as_str()))
            .or_else(|| steps_of.iter().find(|s| s.id == item.id))
            .or_else(|| {
                steps_of.iter().find(|s| {
                    s.pipeline_item_id.as_deref().is_none_or(str::is_empty)
                        && s.title == title_240
                        && !used.contains(&s.id)
                })
            });
        let id = previous.map_or_else(|| item.id.clone(), |p| p.id.clone());
        used.push(id.clone());
        let queued = queued(pipeline, item);
        let status = item_status(pipeline, item)?;
        let snapshot_evidence = if stopped(pipeline) && item.status == "running" {
            pipeline
                .summary
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Pipeline stopped before this item finished.")
        } else {
            item.result.as_deref().unwrap_or_default()
        };
        let snapshot = Snapshot {
            title: title_240.to_owned(),
            status: status.as_str().into(),
            evidence: js_slice(snapshot_evidence, 0, 2000).to_owned(),
        };
        let root = previous.and_then(|p| p.pipeline_snapshot.as_ref().map(|s| (p, s)));
        let root_title = root.filter(|(p, s)| p.title != s.title);
        let root_status = root.filter(|(p, s)| p.status.as_str() != s.status);
        let root_evidence = root.filter(|(p, s)| p.evidence != s.evidence);
        let failed_running = pipeline.status == "failed" && item.status == "running";
        let queued_evidence = queued.map(|q| {
            js_slice(
                &format!(
                    "Queued for next stage boundary: {}",
                    template(q.get("evidence"))
                ),
                0,
                2000,
            )
            .to_owned()
        });
        let step_status = if queued.is_some() {
            StepStatus::Skipped
        } else if failed_running {
            StepStatus::Blocked
        } else if let Some((p, _)) = root_status {
            p.status
        } else {
            status
        };
        let evidence = queued_evidence.clone().unwrap_or_else(|| {
            root_evidence.map_or_else(|| snapshot.evidence.clone(), |(p, _)| p.evidence.clone())
        });
        let snap_status = if failed_running {
            "blocked".to_owned()
        } else if let Some((_, s)) = root_status {
            s.status.clone()
        } else if queued.is_some() {
            "skipped".to_owned()
        } else {
            snapshot.status.clone()
        };
        let snap_evidence = root_evidence.map_or_else(
            || queued_evidence.unwrap_or_else(|| snapshot.evidence.clone()),
            |(_, s)| s.evidence.clone(),
        );
        let title = root_title.map_or_else(|| snapshot.title.clone(), |(p, _)| p.title.clone());
        steps.push(PlanStep {
            pipeline_item_id: Some(item.id.clone()),
            pipeline_snapshot: Some(Snapshot {
                title: root_title.map_or(snapshot.title, |(_, s)| s.title.clone()),
                status: snap_status,
                evidence: snap_evidence,
            }),
            // `planStepSchema`: trimmed, 1–240 characters.
            title: trimmed("step title", &title, 240)?,
            id,
            status: step_status,
            evidence,
        });
    }
    if items.len() > 20 {
        let rest = &items[19..];
        let statuses = rest
            .iter()
            .map(|i| item_status(pipeline, i))
            .collect::<Result<Vec<_>, _>>()?;
        let count = |s: &str| rest.iter().filter(|i| i.status == s).count();
        steps.push(PlanStep {
            pipeline_item_id: None,
            pipeline_snapshot: None,
            id: "remaining-items".into(),
            title: format!("{} additional pipeline items (see details)", rest.len()),
            status: if statuses.contains(&StepStatus::Blocked) {
                StepStatus::Blocked
            } else if rest.iter().any(|i| i.status == "running") {
                StepStatus::Working
            } else if rest
                .iter()
                .all(|i| i.status == "done" || i.status == "skipped")
            {
                StepStatus::Done
            } else {
                StepStatus::Pending
            },
            evidence: format!("{} done; {} skipped.", count("done"), count("skipped")),
        });
    }
    // `.refine`: step ids must be unique.
    for (i, s) in steps.iter().enumerate() {
        if steps[..i].iter().any(|t| t.id == s.id) {
            return Err("Step IDs must be unique".into());
        }
    }
    let details = items
        .iter()
        .map(|i| {
            format!(
                "- [{}] {}\n{}",
                i.status,
                i.title,
                i.detail.as_deref().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let details = trimmed("details", js_slice(&details, 0, 50_000), 50_000)?;
    // Node skips the revision when the stored steps stringify equal to the
    // new ones; the stored steps are parsed in schema key order
    // (`pipelineItemId` first) and the new ones start with `id`, so that
    // comparison never holds and every sync revises. Ported as such.

    let (title, goal) = if let Some(c) = current.filter(|_| in_place) {
        (c.title.clone(), c.goal.clone())
    } else {
        let goal_source = pipeline
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
            .unwrap_or(&pipeline.title);
        (
            js_slice(&pipeline.title, 0, 240).to_owned(),
            js_slice(goal_source.split('\n').next().unwrap_or_default(), 0, 300).to_owned(),
        )
    };
    let title = trimmed("title", &title, 240)?;
    let goal = trimmed("goal", &goal, 2000)?;

    // `reviseWorkPlan` with an in-place base of `{ ...current, steps: [] }`
    // (no completed-step guard) or no base at all (a new plan).
    let old = current.filter(|_| in_place);
    if !in_place && current.is_some_and(WorkPlan::has_pending_feedback) {
        return Err("Handle pending feedback before starting a new plan.".into());
    }
    let revision = state.revision + 1;
    let mut history = old.map(|o| o.history.clone()).unwrap_or_default();
    history.push(HistoryEntry {
        revision: revision.into(),
        summary: "Updated from pipeline execution.".into(),
        at: now.into(),
    });
    let previous = match (in_place, current) {
        (false, Some(c)) => {
            let mut p = state.previous.clone();
            p.push(c.clone());
            last(&p, 20)
        }
        _ => state.previous.clone(),
    };
    Ok(Some(WorkPlanState {
        revision,
        previous,
        current: Some(WorkPlan {
            id: old.map_or_else(|| pipeline.id.clone(), |o| o.id.clone()),
            revision,
            kind: PlanKind::Execution,
            source_pipeline_id: Some(pipeline.id.clone()),
            title,
            goal,
            details: Some(details),
            steps,
            updated_at: now.into(),
            feedback: old.map(|o| o.feedback.clone()).unwrap_or_default(),
            history: last(&history, 100),
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pipeline(id: &str, status: &str, created: i64) -> PipelineView {
        PipelineView {
            id: id.into(),
            status: status.into(),
            title: "Pipe".into(),
            description: Some("Goal line\nmore".into()),
            summary: None,
            created_at_ms: created,
            metadata: json!({}),
        }
    }

    fn item(id: &str, status: &str) -> PlanItemView {
        PlanItemView {
            id: id.into(),
            title: format!("Item {id}"),
            detail: None,
            status: status.into(),
            result: None,
        }
    }

    #[test]
    fn a_fresh_pipeline_starts_a_plan_named_after_it() {
        let p = pipeline("p1", "running", 1);
        let next = project_pipeline_plan(
            &WorkPlanState::default(),
            &p,
            &[item("a", "running"), item("b", "failed")],
            None,
            "t",
        )
        .unwrap()
        .unwrap();
        let c = next.current.unwrap();
        assert_eq!(
            (c.id.as_str(), c.goal.as_str(), next.revision),
            ("p1", "Goal line", 1)
        );
        assert_eq!(c.steps[0].status, StepStatus::Working);
        assert_eq!(c.steps[1].status, StepStatus::Blocked);
        assert_eq!(
            c.details.as_deref(),
            Some("- [running] Item a\n\n- [failed] Item b")
        );
    }

    #[test]
    fn a_foreign_plan_is_kept_and_more_than_twenty_items_fold() {
        let mut state = WorkPlanState::default();
        let p = pipeline("p1", "running", 1);
        let items: Vec<_> = (0..25).map(|i| item(&format!("i{i}"), "done")).collect();
        state = project_pipeline_plan(&state, &p, &items, None, "t")
            .unwrap()
            .unwrap();
        let c = state.current.as_ref().unwrap();
        assert_eq!(c.steps.len(), 20);
        assert_eq!(c.steps[19].id, "remaining-items");
        assert_eq!(c.steps[19].evidence, "6 done; 0 skipped.");
        // Another, still running pipeline does not take the plan over.
        let other = pipeline("p2", "running", 2);
        assert!(
            project_pipeline_plan(&state, &other, &items, Some(&p), "t")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stored_state_parses_like_zod() {
        let s = WorkPlanState::from_stored(Some(&json!({ "revision": 2, "previous": [], "current": {
            "id": "x", "revision": 2, "title": "t", "goal": "g", "updatedAt": "u", "feedback": [], "history": [],
            "extra": 1, "steps": [{ "id": "a", "title": "t", "status": "done" }] } })))
        .unwrap();
        let c = s.current.unwrap();
        assert_eq!(
            (c.kind, c.steps[0].evidence.as_str()),
            (PlanKind::Execution, "")
        );
        assert!(WorkPlanState::from_stored(Some(&Value::Null)).is_err());
        assert_eq!(
            WorkPlanState::from_stored(None).unwrap(),
            WorkPlanState::default()
        );
    }
}
