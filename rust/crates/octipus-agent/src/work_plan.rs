//! The visible work plan as a running pipeline mirrors it
//! (`src/shared/work-plan.ts` `reviseWorkPlan` and
//! `src/db/repositories/pipeline-work-plan.ts` `projectPipelinePlan`).
//!
//! Besides the pipeline projection it holds the coordinator's revisions
//! (`planUpdateSchema`, `planPatchSchema`, `expandWorkPlanPatch`,
//! `reviseWorkPlan`), user feedback (`addPlanFeedback`) and the terminal view
//! (`formatWorkPlan`).
//!
//! Stored state is read the way `workPlanStateSchema.parse` reads it: unknown
//! keys are dropped, `kind` defaults to `execution`, `evidence` to `""`, step
//! titles are trimmed, and an unknown status, `null` for an optional key or a
//! length limit fails.
//!
//! Errors are strings. What Node reports as a `ZodError` starts with
//! `Invalid ` here; every other message is Node's text.

use serde::de::{DeserializeOwned, Error as _, IntoDeserializer as _};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::text::js_slice;
use octipus_models::js::utf16_len;

/// zod's `.optional()`: an absent key is `None`, an explicit `null` fails.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// A zod object: serde's derive would also read a struct from an array.
fn record<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<T, D::Error> {
    T::deserialize(Value::Object(Map::deserialize(d)?)).map_err(D::Error::custom)
}

fn records<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<Vec<T>, D::Error> {
    Vec::<Map<String, Value>>::deserialize(d)?
        .into_iter()
        .map(|m| T::deserialize(Value::Object(m)).map_err(D::Error::custom))
        .collect()
}

fn nullable_record<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::<Map<String, Value>>::deserialize(d)?
        .map(|m| T::deserialize(Value::Object(m)).map_err(D::Error::custom))
        .transpose()
}

fn present_record<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    record(d).map(Some)
}

/// A zod enum: serde's derive would also read a unit variant from `{"done": null}`.
fn name<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<T, D::Error> {
    let s = String::deserialize(d)?;
    T::deserialize(s.into_deserializer()).map_err(|e: serde::de::value::Error| D::Error::custom(e))
}

fn present_name<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    name(d).map(Some)
}

/// `z.number().int().nonnegative()`: `2.0` counts as an integer.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // range-checked
fn js_int<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let n = serde_json::Number::deserialize(d)?;
    n.as_u64()
        .filter(|v| *v < 1 << 53)
        .or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f < 9_007_199_254_740_992.0)
                .map(|f| f as u64)
        })
        .ok_or_else(|| D::Error::custom("expected a nonnegative integer"))
}

// Installed Zod counts Unicode code points for schema string limits. Explicit
// JavaScript `.length` guards (feedback and evidence merging) use UTF-16 below.
fn at_most(field: &str, s: &str, max: usize) -> Result<(), String> {
    if s.chars().count() > max {
        return Err(format!("Invalid work plan {field}"));
    }
    Ok(())
}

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
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pipeline_item_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_record",
        skip_serializing_if = "Option::is_none"
    )]
    pub pipeline_snapshot: Option<Snapshot>,
    pub id: String,
    pub title: String,
    #[serde(deserialize_with = "name")]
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
    #[serde(deserialize_with = "name")]
    pub status: FeedbackStatus,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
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
    #[serde(deserialize_with = "js_int")]
    pub revision: u64,
    #[serde(default, deserialize_with = "name")]
    pub kind: PlanKind,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_pipeline_id: Option<String>,
    pub title: String,
    pub goal: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<String>,
    #[serde(deserialize_with = "records")]
    pub steps: Vec<PlanStep>,
    pub updated_at: String,
    #[serde(deserialize_with = "records")]
    pub feedback: Vec<PlanFeedback>,
    #[serde(deserialize_with = "records")]
    pub history: Vec<HistoryEntry>,
}

impl WorkPlan {
    fn has_pending_feedback(&self) -> bool {
        self.feedback
            .iter()
            .any(|f| f.status == FeedbackStatus::Pending)
    }

    /// `storedPlanSchema`'s limits (and its step-title trim).
    fn check_stored(&mut self) -> Result<(), String> {
        let too_long = self
            .details
            .as_deref()
            .is_some_and(|d| d.chars().count() > 50_000)
            || self.steps.len() > 20
            || self.feedback.len() > 50
            || self.history.len() > 100;
        if too_long {
            return Err("Invalid stored work plan: a length limit is exceeded".into());
        }
        for step in &mut self.steps {
            step.check()?;
        }
        Ok(())
    }
}

impl PlanStep {
    /// `planStepSchema`'s checks; trims the title in place.
    fn check(&mut self) -> Result<(), String> {
        let id = self.id.chars().count();
        if id == 0 || id > 80 {
            return Err("Invalid work plan step id".into());
        }
        self.title = trimmed("step title", &self.title, 240)?;
        at_most("step evidence", &self.evidence, 2000)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WorkPlanState {
    #[serde(deserialize_with = "js_int")]
    pub revision: u64,
    #[serde(deserialize_with = "nullable_record")]
    pub current: Option<WorkPlan>,
    #[serde(deserialize_with = "records")]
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
            |v| {
                let mut state =
                    record::<_, Self>(v).map_err(|e| format!("Invalid stored work plan: {e}"))?;
                if state.previous.len() > 20 {
                    return Err("Invalid stored work plan: more than 20 previous plans".into());
                }
                for plan in state.current.iter_mut().chain(&mut state.previous) {
                    plan.check_stored()?;
                }
                Ok(state)
            },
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
    if t.is_empty() || t.chars().count() > max {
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
    // comparison never holds and every sync revises. Known issue #24
    // (accepted deviation): Rust compares by value, below, once the title
    // and goal are known.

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
    if old.is_some_and(|o| {
        o.title == title
            && o.goal == goal
            && o.details.as_deref() == Some(details.as_str())
            && o.steps == steps
    }) {
        return Ok(None);
    }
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

/// A coordinator's answer to one feedback entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FeedbackResponse {
    pub id: String,
    #[serde(deserialize_with = "name")]
    pub status: FeedbackStatus,
    pub response: String,
}

impl FeedbackResponse {
    fn check(&mut self) -> Result<(), String> {
        if self.status == FeedbackStatus::Pending {
            return Err("Invalid work plan feedback response status".into());
        }
        self.response = trimmed("feedback response", &self.response, 1000)?;
        Ok(())
    }
}

fn check_replies(replies: &mut [FeedbackResponse]) -> Result<(), String> {
    if replies.len() > 50 {
        return Err("Invalid work plan feedbackResponses".into());
    }
    replies.iter_mut().try_for_each(FeedbackResponse::check)
}

fn unique<'a>(mut ids: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    if ids.all(|id| seen.insert(id)) {
        Ok(())
    } else {
        Err("Invalid work plan: Step IDs must be unique".into())
    }
}

/// A full revision (`planUpdateSchema` plus the patch provenance).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanUpdate {
    #[serde(deserialize_with = "js_int")]
    pub revision: u64,
    #[serde(default)]
    pub new_plan: bool,
    #[serde(default, deserialize_with = "name")]
    pub kind: PlanKind,
    pub title: String,
    pub goal: String,
    #[serde(default, deserialize_with = "present")]
    pub details: Option<String>,
    #[serde(deserialize_with = "records")]
    pub steps: Vec<PlanStep>,
    pub summary: String,
    #[serde(default, deserialize_with = "records")]
    pub feedback_responses: Vec<FeedbackResponse>,
    /// Steps whose evidence a patch set explicitly (Node's
    /// `explicitEvidenceUpdates`, never read from model input).
    #[serde(skip)]
    pub explicit_evidence_updates: Vec<String>,
}

impl PlanUpdate {
    /// `planUpdateSchema.parse(v)`.
    ///
    /// # Errors
    /// What the schema rejects.
    pub fn parse(v: &Value) -> Result<Self, String> {
        let mut u = record::<_, Self>(v).map_err(|e| format!("Invalid work plan update: {e}"))?;
        u.check()?;
        Ok(u)
    }

    fn check(&mut self) -> Result<(), String> {
        self.title = trimmed("title", &self.title, 240)?;
        self.goal = trimmed("goal", &self.goal, 2000)?;
        if let Some(d) = &self.details {
            self.details = Some(trimmed("details", d, 50_000)?);
        }
        self.summary = trimmed("summary", &self.summary, 1000)?;
        if self.steps.is_empty() || self.steps.len() > 20 {
            return Err("Invalid work plan steps".into());
        }
        self.steps.iter_mut().try_for_each(PlanStep::check)?;
        check_replies(&mut self.feedback_responses)?;
        unique(self.steps.iter().map(|s| s.id.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepUpdate {
    pub id: String,
    #[serde(default, deserialize_with = "present")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "present_name")]
    pub status: Option<StepStatus>,
    #[serde(default, deserialize_with = "present")]
    pub evidence: Option<String>,
}

/// `planPatchSchema`: patch existing steps; omitted fields are preserved.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanPatch {
    /// Only `false` is accepted.
    #[serde(default, deserialize_with = "present")]
    pub new_plan: Option<bool>,
    #[serde(deserialize_with = "js_int")]
    pub revision: u64,
    pub summary: String,
    #[serde(default, deserialize_with = "present_name")]
    pub kind: Option<PlanKind>,
    #[serde(default, deserialize_with = "present")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub goal: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub details: Option<String>,
    #[serde(default, deserialize_with = "records")]
    pub step_updates: Vec<StepUpdate>,
    #[serde(default, deserialize_with = "records")]
    pub feedback_responses: Vec<FeedbackResponse>,
}

impl PlanPatch {
    /// `planPatchSchema.parse(v)`.
    ///
    /// # Errors
    /// What the schema rejects (unknown keys included).
    pub fn parse(v: &Value) -> Result<Self, String> {
        let mut p = record::<_, Self>(v).map_err(|e| format!("Invalid work plan patch: {e}"))?;
        if p.new_plan == Some(true) {
            return Err("Invalid work plan patch: newPlan must be false".into());
        }
        p.summary = trimmed("summary", &p.summary, 1000)?;
        for (field, value, max) in [
            ("title", &mut p.title, 240),
            ("goal", &mut p.goal, 2000),
            ("details", &mut p.details, 50_000),
        ] {
            if let Some(v) = value {
                *v = trimmed(field, v, max)?;
            }
        }
        if p.step_updates.len() > 20 {
            return Err("Invalid work plan stepUpdates".into());
        }
        for u in &mut p.step_updates {
            let id = u.id.chars().count();
            if id == 0 || id > 80 {
                return Err("Invalid work plan step id".into());
            }
            if let Some(t) = &u.title {
                u.title = Some(trimmed("step title", t, 240)?);
            }
            if let Some(e) = &u.evidence {
                at_most("step evidence", e, 2000)?;
            }
        }
        check_replies(&mut p.feedback_responses)?;
        unique(p.step_updates.iter().map(|u| u.id.as_str()))?;
        Ok(p)
    }
}

fn check_revision(state: &WorkPlanState, revision: u64) -> Result<(), String> {
    if revision == state.revision {
        return Ok(());
    }
    let r = state.revision;
    Err(format!(
        "Plan changed: the current revision is {r}. Resend with revision {r}."
    ))
}

/// `expandWorkPlanPatch`: the full revision a patch stands for.
///
/// # Errors
/// A stale revision, no plan yet, an unknown step, or a merged plan the
/// update schema rejects.
pub fn expand_work_plan_patch(
    state: &WorkPlanState,
    patch: PlanPatch,
) -> Result<PlanUpdate, String> {
    check_revision(state, patch.revision)?;
    let plan = state
        .current
        .as_ref()
        .ok_or("Publish a full plan before patching steps.")?;
    if let Some(u) = patch
        .step_updates
        .iter()
        .find(|u| !plan.steps.iter().any(|s| s.id == u.id))
    {
        return Err(format!(
            "Unknown plan step \"{}\". Read the plan or submit a full update to add steps.",
            u.id
        ));
    }
    let steps = plan
        .steps
        .iter()
        .map(|step| {
            let mut step = step.clone();
            if let Some(u) = patch.step_updates.iter().find(|u| u.id == step.id) {
                step.title = u.title.clone().unwrap_or(step.title);
                step.status = u.status.unwrap_or(step.status);
                step.evidence = u.evidence.clone().unwrap_or(step.evidence);
            }
            step
        })
        .collect();
    let mut update = PlanUpdate {
        revision: patch.revision,
        new_plan: false,
        kind: patch.kind.unwrap_or(plan.kind),
        title: patch.title.unwrap_or_else(|| plan.title.clone()),
        goal: patch.goal.unwrap_or_else(|| plan.goal.clone()),
        details: patch.details.or_else(|| plan.details.clone()),
        steps,
        summary: patch.summary,
        feedback_responses: patch.feedback_responses,
        explicit_evidence_updates: patch
            .step_updates
            .into_iter()
            .filter(|u| u.evidence.is_some())
            .map(|u| u.id)
            .collect(),
    };
    update.check()?;
    Ok(update)
}

/// The `update_work_plan` arguments as the tool reads them: a patch unless
/// they carry `steps` or `newPlan: true`.
///
/// # Errors
/// See [`PlanPatch::parse`], [`expand_work_plan_patch`], [`PlanUpdate::parse`].
pub fn parse_work_plan_input(state: &WorkPlanState, args: &Value) -> Result<PlanUpdate, String> {
    if args.get("steps").is_none() && args.get("newPlan") != Some(&Value::Bool(true)) {
        expand_work_plan_patch(state, PlanPatch::parse(args)?)
    } else {
        PlanUpdate::parse(args)
    }
}

/// `reviseWorkPlan`: apply an explicit revision, keeping completed steps and
/// feedback. `now` is the ISO time of the revision; `new_id` names a new plan.
///
/// # Errors
/// A stale revision, pending feedback on `newPlan`, a dropped or reopened
/// completed step, over-long merged evidence, or an unknown feedback reply.
pub fn revise_work_plan(
    state: &WorkPlanState,
    input: PlanUpdate,
    now: &str,
    new_id: impl FnOnce() -> String,
) -> Result<WorkPlanState, String> {
    check_revision(state, input.revision)?;
    let old = if input.new_plan {
        None
    } else {
        state.current.as_ref()
    };
    if input.new_plan
        && state
            .current
            .as_ref()
            .is_some_and(WorkPlan::has_pending_feedback)
    {
        return Err("Handle pending feedback before starting a new plan.".into());
    }
    let old_steps = old.map_or(&[][..], |o| o.steps.as_slice());
    let mut steps = input.steps;
    for s in &mut steps {
        if let Some(p) = old_steps.iter().find(|p| p.id == s.id) {
            s.pipeline_item_id = p.pipeline_item_id.clone().or(s.pipeline_item_id.take());
            s.pipeline_snapshot = p.pipeline_snapshot.clone().or(s.pipeline_snapshot.take());
        }
    }
    // A completed step stays as recorded: still present, still done, its
    // stored title and evidence winning over the resend's wording. Explicit
    // evidence patches may append new observations.
    for step in old_steps.iter().filter(|s| s.status == StepStatus::Done) {
        let sent = steps
            .iter_mut()
            .find(|s| s.id == step.id)
            .filter(|s| s.status == StepStatus::Done)
            .ok_or_else(|| {
                format!(
                    "Step \"{}\" is completed and must stay in the plan as done, with its evidence. Add a follow-up step for further work instead.",
                    step.id
                )
            })?;
        sent.title.clone_from(&step.title);
        let explicit = input.explicit_evidence_updates.contains(&step.id)
            && !octipus_models::js::trim(&sent.evidence).is_empty();
        if !explicit || step.evidence.contains(sent.evidence.as_str()) {
            sent.evidence.clone_from(&step.evidence);
        } else if !sent.evidence.contains(step.evidence.as_str()) {
            sent.evidence = format!("{}\n\n{}", step.evidence, sent.evidence);
        }
        // Unlike Zod's string limits, this explicit Node `.length` guard
        // counts UTF-16 units, including when the addition contains old text.
        if explicit && utf16_len(&sent.evidence) > 2000 {
            return Err(format!(
                "Step \"{}\" evidence exceeds 2000 characters. Add a follow-up step instead.",
                step.id
            ));
        }
    }
    let mut feedback = old.map(|o| o.feedback.clone()).unwrap_or_default();
    for reply in input.feedback_responses {
        let item = feedback
            .iter_mut()
            .find(|f| f.id == reply.id)
            .filter(|f| f.status == FeedbackStatus::Pending)
            .ok_or("Feedback is missing or already handled.")?;
        item.status = reply.status;
        item.response = Some(reply.response);
    }
    // Explicit coordinator revisions take ownership: `source_pipeline_id` is
    // not copied; the pipeline projection sets it again.
    let revision = state.revision + 1;
    let mut history = old.map(|o| o.history.clone()).unwrap_or_default();
    history.push(HistoryEntry {
        revision: revision.into(),
        summary: input.summary,
        at: now.into(),
    });
    let previous = match (&state.current, input.new_plan) {
        (Some(c), true) => {
            let mut p = state.previous.clone();
            p.push(c.clone());
            last(&p, 20)
        }
        _ => state.previous.clone(),
    };
    Ok(WorkPlanState {
        revision,
        previous,
        current: Some(WorkPlan {
            id: old.map_or_else(new_id, |o| o.id.clone()),
            revision,
            kind: input.kind,
            source_pipeline_id: None,
            title: input.title,
            goal: input.goal,
            details: input
                .details
                .or_else(|| old.and_then(|o| o.details.clone())),
            steps,
            updated_at: now.into(),
            feedback,
            history: last(&history, 100),
        }),
    })
}

/// `addPlanFeedback`: record user feedback as pending. `id` names the entry,
/// `now` is its ISO creation time.
///
/// # Errors
/// A different plan or revision, empty or over-long text, or 50 entries.
pub fn add_plan_feedback(
    state: &WorkPlanState,
    plan_id: &str,
    revision: u64,
    text: &str,
    now: &str,
    id: String,
) -> Result<WorkPlanState, String> {
    let current = state
        .current
        .as_ref()
        .filter(|c| c.id == plan_id && state.revision == revision)
        .ok_or("Plan changed. Refresh and try again.")?;
    let text = octipus_models::js::trim(text);
    if text.is_empty() || utf16_len(text) > 2000 {
        return Err("Feedback must contain 1–2000 characters.".into());
    }
    if current.feedback.len() >= 50 {
        return Err("This plan has reached its feedback limit.".into());
    }
    let mut current = current.clone();
    current.revision = state.revision + 1;
    current.feedback.push(PlanFeedback {
        id,
        text: text.into(),
        created_at: now.into(),
        status: FeedbackStatus::Pending,
        response: None,
    });
    Ok(WorkPlanState {
        revision: current.revision,
        current: Some(current),
        previous: state.previous.clone(),
    })
}

/// `formatWorkPlan`: plain text for terminal clients, no control characters.
#[must_use]
pub fn format_work_plan(state: &WorkPlanState, compact: bool) -> String {
    let Some(plan) = &state.current else {
        return "No plan published yet.".into();
    };
    let control = |c: char| matches!(c, '\0'..='\x1f' | '\x7f'..='\u{9f}');
    let clean = |t: &str| t.replace(control, " ");
    let done = plan
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Done)
        .count();
    let current = plan
        .steps
        .iter()
        .find(|s| matches!(s.status, StepStatus::Working | StepStatus::Blocked));
    let summary = format!(
        "{done}/{} steps done{}",
        plan.steps.len(),
        current.map_or_else(String::new, |c| format!(
            " · {}: {}",
            c.status.as_str(),
            clean(&c.title)
        ))
    );
    let label = match plan.kind {
        PlanKind::Proposal => "Proposed",
        PlanKind::Execution => "Execution",
    };
    let head = format!(
        "{label} · {} · revision {}",
        clean(&plan.title),
        state.revision
    );
    if compact {
        return format!("{head} · {summary}");
    }
    let mut lines = vec![head, clean(&plan.goal), summary, String::new()];
    for step in &plan.steps {
        let mark = match step.status {
            StepStatus::Done => "[x]",
            StepStatus::Working => "[>]",
            StepStatus::Blocked => "[!]",
            StepStatus::Skipped => "[-]",
            StepStatus::Pending => "[ ]",
        };
        let evidence = clean(&step.evidence);
        lines.push(format!(
            "{mark} {} ({})",
            clean(&step.title),
            step.status.as_str()
        ));
        lines.push(format!(
            "    {}",
            if evidence.is_empty() {
                "No evidence or checks recorded yet."
            } else {
                &evidence
            }
        ));
    }
    if let Some(details) = plan.details.as_ref().filter(|d| !d.is_empty()) {
        let block = details
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace(|c| control(c) && !matches!(c, '\t' | '\n' | '\r'), " ");
        lines.extend([String::new(), "Detailed plan:".into(), block]);
    }
    for f in &plan.feedback {
        let status = match f.status {
            FeedbackStatus::Pending => "pending",
            FeedbackStatus::Applied => "applied",
            FeedbackStatus::NeedsClarification => "needs_clarification",
        };
        lines.push(String::new());
        lines.push(format!("Feedback ({status}): {}", clean(&f.text)));
        if let Some(r) = f.response.as_deref().filter(|r| !r.is_empty()) {
            lines.push(clean(r));
        }
    }
    lines.extend([
        String::new(),
        "Steps report work progress, not independent verification.".into(),
        "/plan-feedback <change> to give feedback. /plan on to explore before implementation."
            .into(),
    ]);
    lines.join("\n")
}

// ------------------------------------------------------------ syncWorkPlan

/// Why [`sync_work_plan`] failed.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// A stored row that does not parse, or what `planUpdateSchema` rejects.
    #[error("{0}")]
    Invalid(String),
}

/// A `plan_items` row as the projection reads it: id, title, detail, status, result.
type ItemRow = (String, String, Option<String>, String, Option<String>);

const PIPELINE_ROW: &str = "json_build_object('id', id, 'status', status, 'title', title,
    'description', description, 'summary', summary, 'metadata', coalesce(metadata, '{}'::jsonb),
    'sessionId', session_id, 'userId', user_id,
    'createdMs', floor(extract(epoch FROM created_at) * 1000)::bigint)::text";

fn parse_row(row: &str) -> Result<Value, SyncError> {
    serde_json::from_str(row).map_err(|e| SyncError::Invalid(e.to_string()))
}

fn text_of(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn pipeline_view(v: &Value) -> PipelineView {
    PipelineView {
        id: text_of(&v["id"]).unwrap_or_default(),
        status: text_of(&v["status"]).unwrap_or_default(),
        title: text_of(&v["title"]).unwrap_or_default(),
        description: text_of(&v["description"]),
        summary: text_of(&v["summary"]),
        created_at_ms: v["createdMs"].as_i64().unwrap_or_default(),
        metadata: v["metadata"].clone(),
    }
}

/// One `pipelines` row as [`PIPELINE_ROW`] JSON; `$1` and `$2` bound.
async fn pipeline_row(
    conn: &mut sqlx::PgConnection,
    filter: &str,
    a: &str,
    b: &str,
) -> Result<Option<Value>, SyncError> {
    let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {PIPELINE_ROW} FROM pipelines WHERE {filter}"
    )))
    .bind(a)
    .bind(b)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_deref().map(parse_row).transpose()
}

/// `syncWorkPlan` (pipeline-repository.ts): project the pipeline's plan into
/// its session's visible work plan, unless the session is in plan mode or
/// the plan is unchanged. Run inside the transaction of the write it
/// mirrors, as Node does: it locks the session row.
///
/// # Errors
/// Database failures, an unparsable stored plan, or a projection
/// `planUpdateSchema` rejects.
pub async fn sync_work_plan(
    conn: &mut sqlx::PgConnection,
    pipeline_id: &str,
) -> Result<(), SyncError> {
    let Some(row) = pipeline_row(conn, "id = $1::uuid AND $2 = ''", pipeline_id, "").await? else {
        return Ok(());
    };
    let pipeline = pipeline_view(&row);
    let session_id = text_of(&row["sessionId"]).unwrap_or_default();
    let user_id = text_of(&row["userId"]).unwrap_or_default();
    let session: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT context::text, metadata::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
    )
    .bind(&session_id)
    .bind(&user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((context, metadata)) = session else {
        return Ok(());
    };
    let context = context.as_deref().map(parse_row).transpose()?;
    let metadata = metadata.as_deref().map(parse_row).transpose()?;
    // `session.context?.planMode`: JavaScript truthiness.
    let plan_mode = context
        .as_ref()
        .and_then(|c| c.get("planMode"))
        .is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            Value::String(s) => !s.is_empty(),
            _ => true,
        });
    if plan_mode {
        return Ok(());
    }
    let state = WorkPlanState::from_stored(metadata.as_ref().and_then(|m| m.get("workPlan")))
        .map_err(SyncError::Invalid)?;
    let rows: Vec<ItemRow> = sqlx::query_as(
        "SELECT id::text, title, detail, status::text, result FROM plan_items
          WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at",
    )
    .bind(pipeline_id)
    .fetch_all(&mut *conn)
    .await?;
    let items: Vec<PlanItemView> = rows
        .into_iter()
        .map(|(id, title, detail, status, result)| PlanItemView {
            id,
            title,
            detail,
            status,
            result,
        })
        .collect();
    let previous_id = state
        .current
        .as_ref()
        .and_then(|c| c.source_pipeline_id.as_deref())
        .filter(|id| !id.is_empty() && *id != pipeline_id);
    let previous = match previous_id {
        Some(id) => pipeline_row(
            conn,
            "id::text = $1 AND session_id = $2::uuid",
            id,
            &session_id,
        )
        .await?
        .map(|p| pipeline_view(&p)),
        None => None,
    };
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let Some(next) = project_pipeline_plan(&state, &pipeline, &items, previous.as_ref(), &now)
        .map_err(SyncError::Invalid)?
    else {
        return Ok(());
    };
    let next = serde_json::to_string(&next).map_err(|e| SyncError::Invalid(e.to_string()))?;
    sqlx::query(
        "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{workPlan}', $1::jsonb),
            updated_at = now() WHERE id = $2::uuid",
    )
    .bind(next)
    .bind(&session_id)
    .execute(conn)
    .await?;
    Ok(())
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

    /// Known issue #24: a sync whose projection equals the stored plan by
    /// value writes no revision; a real change still revises.
    #[test]
    fn identical_projection_keeps_the_revision_issue24() {
        let p = pipeline("p1", "running", 1);
        let items = [item("a", "running"), item("b", "pending")];
        let state = project_pipeline_plan(&WorkPlanState::default(), &p, &items, None, "t1")
            .unwrap()
            .unwrap();
        // Round-trip through storage, as `sync_work_plan` reads it back.
        let stored = serde_json::to_value(&state).unwrap();
        let state = WorkPlanState::from_stored(Some(&stored)).unwrap();
        assert!(
            project_pipeline_plan(&state, &p, &items, None, "t2")
                .unwrap()
                .is_none()
        );
        let changed = [item("a", "done"), item("b", "pending")];
        let next = project_pipeline_plan(&state, &p, &changed, None, "t3")
            .unwrap()
            .unwrap();
        assert_eq!(next.revision, state.revision + 1);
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

/// Known issue #20: one plan item in the live, uncapped view of a run.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemProgress {
    pub id: String,
    pub title: String,
    pub status: String,
    /// The stage it is in or last ran (`lane.stage`, else the run's current
    /// stage while it runs).
    pub phase: Option<String>,
    pub commit: Option<String>,
    pub tokens: i64,
}

/// Known issue #20: every item of the run with its status, phase, commit and
/// tokens, plus totals and per-phase progress. Never paged or folded: the
/// visible work plan keeps Node's 20-step fold; this view is the complete one.
#[must_use]
pub fn plan_view(items: &[ItemProgress]) -> Value {
    let count = |s: &str| items.iter().filter(|i| i.status == s).count();
    let mut phases: Map<String, Value> = Map::new();
    for i in items {
        let key = i.phase.clone().unwrap_or_else(|| "not started".to_owned());
        let entry = phases
            .entry(key)
            .or_insert_with(|| serde_json::json!({ "done": 0, "total": 0 }));
        entry["total"] = (entry["total"].as_u64().unwrap_or(0) + 1).into();
        if i.status == "done" {
            entry["done"] = (entry["done"].as_u64().unwrap_or(0) + 1).into();
        }
    }
    serde_json::json!({
        "items": items,
        "totals": {
            "total": items.len(), "done": count("done"), "working": count("running"),
            "pending": count("pending"), "failed": count("failed"), "skipped": count("skipped"),
            "tokens": items.iter().map(|i| i.tokens).sum::<i64>(),
        },
        "byPhase": phases,
    })
}

/// Loads [`plan_view`] for a pipeline from its items and metadata.
///
/// # Errors
/// A database error.
pub async fn load_plan_view(db: &sqlx::PgPool, pipeline_id: &str) -> Result<Value, sqlx::Error> {
    let meta: Option<String> = sqlx::query_scalar(
        "SELECT json_build_object('metadata', metadata, 'node',
            (SELECT name FROM pipeline_nodes n WHERE n.pipeline_id = p.id AND n.node_key = p.current_node_key LIMIT 1))::text
           FROM pipelines p WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_optional(db)
    .await?;
    let meta: Value = meta
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or(Value::Null);
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, title, status::text, lane->>'stage' FROM plan_items
          WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at",
    )
    .bind(pipeline_id)
    .fetch_all(db)
    .await?;
    let m = &meta["metadata"];
    let items: Vec<ItemProgress> = rows
        .into_iter()
        .map(|(id, title, status, stage)| ItemProgress {
            phase: match status.as_str() {
                "done" | "skipped" | "failed" => Some(status.clone()),
                "running" => stage.or_else(|| meta["node"].as_str().map(str::to_owned)),
                _ => stage,
            },
            commit: m["itemCommits"][&id].as_str().map(str::to_owned),
            tokens: m["tokensByItem"][&id].as_i64().unwrap_or(0),
            id,
            title,
            status,
        })
        .collect();
    Ok(plan_view(&items))
}

#[cfg(test)]
mod plan_view_tests {
    use super::*;

    /// Known issue #20: 120 items are all listed, with exact totals.
    #[test]
    fn plan_view_lists_every_item_with_totals_issue20() {
        let items: Vec<ItemProgress> = (0..120)
            .map(|n| ItemProgress {
                id: format!("i{n}"),
                title: format!("item {n}"),
                status: match n.cmp(&45) {
                    std::cmp::Ordering::Less => "done",
                    std::cmp::Ordering::Equal => "running",
                    std::cmp::Ordering::Greater => "pending",
                }
                .into(),
                phase: (n <= 45).then(|| {
                    if n < 45 {
                        "done".into()
                    } else {
                        "Testing".into()
                    }
                }),
                commit: (n < 45).then(|| format!("c{n}")),
                tokens: if n <= 45 { 10 } else { 0 },
            })
            .collect();
        let v = plan_view(&items);
        assert_eq!(v["items"].as_array().unwrap().len(), 120);
        assert_eq!(v["items"][119]["title"], "item 119");
        assert_eq!(v["items"][3]["commit"], "c3");
        assert_eq!(v["totals"]["total"], 120);
        assert_eq!(v["totals"]["done"], 45);
        assert_eq!(v["totals"]["working"], 1);
        assert_eq!(v["totals"]["pending"], 74);
        assert_eq!(v["totals"]["tokens"], 460);
        assert_eq!(
            v["byPhase"]["Testing"],
            serde_json::json!({ "done": 0, "total": 1 })
        );
        assert_eq!(v["byPhase"]["not started"]["total"], 74);
    }
}
