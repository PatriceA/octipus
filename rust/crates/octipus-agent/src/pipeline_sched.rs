//! Item-level scheduling shared by the serial walker and the lanes (known
//! issues #3, #7, #43, #46, #48): a decision, a deferral or a parked QA loop
//! holds only its own item (`plan_items.lane.block`), an item waits for its
//! declared and named prerequisites, and what a parked item waits on is
//! admitted first so a run-alone item cannot deadlock behind it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::pipeline_walk::{PlanItem, get_plan_items, load_item_lanes};

/// An unanswered user decision: released by a resume.
pub const DECISION: &str = "decision";
/// A stage's deferral: released when its time comes or by a resume.
pub const DEFERRED: &str = "deferred";
/// A QA loop parked after identical failures without a new commit (#46).
pub const QA_PARKED: &str = "qa_parked";

/// Consecutive identical QA failures with no new commit before an item is
/// parked (`metadata.qaRepeatLimit` overrides). Above the default retry
/// budget, so a fresh item still escalates first; it stops the loop a
/// rework, continue or resume would otherwise repeat without limit.
pub const QA_REPEAT_LIMIT: u64 = 5;

/// Why an item with this `plan_items.lane` may not start now; `None` once
/// released (a deferral whose time has come counts as released).
#[must_use]
pub fn hold(lane: &Value, now: DateTime<Utc>) -> Option<String> {
    let block = lane.get("block")?;
    let reason = block["reason"].as_str().unwrap_or("held").to_owned();
    match block["kind"].as_str()? {
        DEFERRED => until(block).is_some_and(|u| u > now).then_some(reason),
        DECISION | QA_PARKED => Some(reason),
        _ => None,
    }
}

fn until(block: &Value) -> Option<DateTime<Utc>> {
    block["until"]
        .as_str()
        .and_then(|u| DateTime::parse_from_rfc3339(u).ok())
        .map(|u| u.with_timezone(&Utc))
}

/// #46: the other plan items `item`'s acceptance names, by id or by the
/// first 8 characters of it, except items that name or declare it back
/// (two items naming each other would otherwise wait for ever).
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn named(
    item: &PlanItem,
    items: &[PlanItem],
    deps: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let names = |a: &PlanItem, b: &PlanItem| {
        a.id != b.id && b.id.len() >= 8 && a.acceptance.iter().any(|c| c.contains(&b.id[..8]))
    };
    items
        .iter()
        .filter(|other| names(item, other))
        .filter(|other| {
            !names(other, item) && !deps.get(&other.id).is_some_and(|d| d.contains(&item.id))
        })
        .map(|other| other.id.clone())
        .collect()
}

/// The plan as the scheduler sees it at one boundary.
pub struct Plan {
    pub items: Vec<PlanItem>,
    /// `plan_items.lane` per id (`Null` when none).
    pub lanes: HashMap<String, Value>,
    /// Declared `dependsOn` plus named prerequisites, per id.
    pub deps: HashMap<String, Vec<String>>,
    /// Items with saved work to continue: a lane checkpoint, a serial
    /// `deferredItems` walk or a hold.
    pub parked: HashSet<String>,
}

impl Plan {
    /// Build from rows (`declared`: each item's `dependsOn`).
    #[must_use]
    #[allow(clippy::implicit_hasher)]
    pub fn new(
        items: Vec<PlanItem>,
        lanes: HashMap<String, Value>,
        declared: &HashMap<String, Vec<String>>,
        deferred_walks: &HashSet<String>,
    ) -> Self {
        let deps = items
            .iter()
            .map(|i| {
                let mut d = declared.get(&i.id).cloned().unwrap_or_default();
                for n in named(i, &items, declared) {
                    if !d.contains(&n) {
                        d.push(n);
                    }
                }
                (i.id.clone(), d)
            })
            .collect();
        let parked = items
            .iter()
            .filter(|i| {
                deferred_walks.contains(&i.id)
                    || lanes.get(&i.id).is_some_and(|l| {
                        l.get("walk").is_some_and(Value::is_object)
                            || l.get("block").is_some_and(Value::is_object)
                    })
            })
            .map(|i| i.id.clone())
            .collect();
        Self {
            items,
            lanes,
            deps,
            parked,
        }
    }

    /// Read the plan of `pipeline` (the serial walk's parked walks come from
    /// `metadata.deferredItems`).
    ///
    /// # Errors
    /// The database refuses a read.
    pub async fn load(db: &PgPool, pipeline: &str) -> Result<Self, sqlx::Error> {
        let items = get_plan_items(db, pipeline)
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let declared = Box::pin(load_item_lanes(db, pipeline))
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
            .into_iter()
            .map(|(k, v)| (k, v.depends_on))
            .collect();
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id::text, lane::text FROM plan_items WHERE pipeline_id = $1::uuid",
        )
        .bind(pipeline)
        .fetch_all(db)
        .await?;
        let lanes = rows
            .into_iter()
            .map(|(id, l)| {
                let l = l
                    .and_then(|l| serde_json::from_str(&l).ok())
                    .unwrap_or(Value::Null);
                (id, l)
            })
            .collect();
        let walks: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT ARRAY(SELECT jsonb_object_keys(CASE WHEN jsonb_typeof(metadata->'deferredItems') = 'object'
                THEN metadata->'deferredItems' ELSE '{}'::jsonb END)) FROM pipelines WHERE id = $1::uuid",
        )
        .bind(pipeline)
        .fetch_optional(db)
        .await?;
        let walks = walks.unwrap_or_default().into_iter().collect();
        Ok(Self::new(items, lanes, &declared, &walks))
    }

    /// Merged or skipped items.
    #[must_use]
    pub fn settled(&self) -> HashSet<String> {
        self.items
            .iter()
            .filter(|i| matches!(i.status.as_str(), "done" | "skipped"))
            .map(|i| i.id.clone())
            .collect()
    }

    /// `id`'s prerequisites that are not merged yet.
    #[must_use]
    pub fn open_prerequisites(&self, id: &str) -> Vec<String> {
        let settled = self.settled();
        self.deps
            .get(id)
            .into_iter()
            .flatten()
            .filter(|d| !settled.contains(*d) && self.items.iter().any(|i| &i.id == *d))
            .cloned()
            .collect()
    }

    /// `id`'s hold, if any.
    #[must_use]
    pub fn hold(&self, id: &str, now: DateTime<Utc>) -> Option<String> {
        self.lanes.get(id).and_then(|l| hold(l, now))
    }

    /// #43: what a parked item waits on (transitively) goes first, then
    /// the parked items themselves; everything else keeps its ordinal.
    #[must_use]
    pub fn priority(&self) -> HashSet<String> {
        let mut out: HashSet<String> = HashSet::new();
        let mut stack: Vec<String> = self
            .parked
            .iter()
            .flat_map(|p| self.open_prerequisites(p))
            .collect();
        while let Some(id) = stack.pop() {
            if out.insert(id.clone()) {
                stack.extend(self.open_prerequisites(&id));
            }
        }
        out
    }

    /// The admission key: awaited items, then parked ones, then ordinal.
    #[must_use]
    #[allow(clippy::implicit_hasher)]
    pub fn rank(&self, item: &PlanItem, priority: &HashSet<String>) -> (u8, i32) {
        let class = if priority.contains(&item.id) {
            0
        } else if self.parked.contains(&item.id) {
            1
        } else {
            2
        };
        (class, item.ordinal)
    }

    /// Pending items in admission order.
    #[must_use]
    pub fn pending_in_order(&self) -> Vec<&PlanItem> {
        let priority = self.priority();
        let mut pending: Vec<&PlanItem> = self
            .items
            .iter()
            .filter(|i| i.status == "pending")
            .collect();
        pending.sort_by_key(|i| self.rank(i, &priority));
        pending
    }

    /// Why `id` cannot start now: a hold, else open prerequisites.
    #[must_use]
    pub fn waits(&self, id: &str, now: DateTime<Utc>) -> Option<String> {
        if let Some(h) = self.hold(id, now) {
            return Some(h);
        }
        let open = self.open_prerequisites(id);
        (!open.is_empty()).then(|| {
            let names: Vec<String> = open
                .iter()
                .map(|d| {
                    self.items.iter().find(|i| &i.id == d).map_or_else(
                        || d.clone(),
                        |i| format!("{} \"{}\"", &d[..d.len().min(8)], i.title),
                    )
                })
                .collect();
            format!("waiting for {} to merge", names.join(", "))
        })
    }

    /// The serial walker's next item: the first pending one, in admission
    /// order, with no hold and every prerequisite merged.
    #[must_use]
    pub fn pick(&self, now: DateTime<Utc>) -> Option<&PlanItem> {
        self.pending_in_order()
            .into_iter()
            .find(|i| self.waits(&i.id, now).is_none())
    }

    /// The pause summary when pending items remain but none may start, and
    /// the earliest deferral (`(until, item id)`) that should wake the run.
    #[must_use]
    pub fn stalled(&self, now: DateTime<Utc>) -> (String, Option<(String, String)>) {
        let waits: Vec<(&PlanItem, String)> = self
            .pending_in_order()
            .into_iter()
            .filter_map(|i| self.waits(&i.id, now).map(|w| (i, w)))
            .collect();
        let wake = waits
            .iter()
            .filter_map(|(i, _)| {
                let block = self.lanes.get(&i.id)?.get("block")?;
                (block["kind"] == DEFERRED)
                    .then(|| until(block))
                    .flatten()
                    .map(|u| (u, i.id.clone()))
            })
            // The first in plan order when several wake at the same time.
            .min_by_key(|(u, _)| *u)
            .map(|(u, i)| (u.to_rfc3339_opts(chrono::SecondsFormat::Millis, true), i));
        let summary = match waits.as_slice() {
            [(_, only)] if self.hold(&waits[0].0.id, now).is_some() => only.clone(),
            _ => format!(
                "No plan item can start: {}. Resume once the holds are settled.",
                waits
                    .iter()
                    .map(|(i, w)| format!("\"{}\" {w}", i.title))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        (summary, wake)
    }
}

/// #43 #46 #48: add dependencies to `item`. Each reference is an item id
/// or a unique prefix of at least 8 characters naming an open item of the
/// plan; one that would close a cycle is left out. Returns the ids added.
///
/// # Errors
/// The database refuses a read or the write.
pub async fn add_dependencies(
    db: &PgPool,
    pipeline: &str,
    item: &str,
    refs: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    let plan = Plan::load(db, pipeline).await?;
    let mut declared: HashMap<String, Vec<String>> = Box::pin(load_item_lanes(db, pipeline))
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        .into_iter()
        .map(|(k, v)| (k, v.depends_on))
        .collect();
    let settled = plan.settled();
    let mut added = Vec::new();
    for r in refs {
        let r = r.trim();
        let hits: Vec<&PlanItem> = plan
            .items
            .iter()
            .filter(|i| r.len() >= 8 && i.id.starts_with(r))
            .collect();
        let [target] = hits.as_slice() else { continue };
        let entry = declared.entry(item.to_owned()).or_default();
        if target.id == item || settled.contains(&target.id) || entry.contains(&target.id) {
            continue;
        }
        entry.push(target.id.clone());
        let nodes: Vec<crate::pipeline_lanes::DependencyNode<'_>> = plan
            .items
            .iter()
            .map(|i| {
                let d = declared.get(&i.id).map_or(&[][..], Vec::as_slice);
                (i.id.as_str(), i.title.as_str(), d)
            })
            .collect();
        if crate::pipeline_lanes::check_dependencies(&nodes).is_err() {
            if let Some(e) = declared.get_mut(item) {
                e.retain(|d| d != &target.id);
            }
            continue;
        }
        added.push(target.id.clone());
    }
    if !added.is_empty() {
        sqlx::query(
            "UPDATE plan_items SET depends_on = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(item)
        .bind(json!(declared.get(item)).to_string())
        .execute(db)
        .await?;
    }
    Ok(added)
}

/// #46: count a QA failure of `item`. The same findings (`fingerprint`)
/// at the same workspace head as last time extend the streak; anything
/// else starts it again. At the limit (`metadata.qaRepeatLimit`, default
/// [`QA_REPEAT_LIMIT`]) the item is held as [`QA_PARKED`] and the reason
/// returned.
///
/// # Errors
/// The database refuses a read or the write.
pub async fn qa_repeat(
    db: &PgPool,
    pipeline: &str,
    item: &str,
    fingerprint: &str,
    head: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    let (lane, limit): (Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT i.lane::text, (p.metadata->>'qaRepeatLimit')::bigint FROM plan_items i
           JOIN pipelines p ON p.id = i.pipeline_id WHERE i.id = $1::uuid AND p.id = $2::uuid",
    )
    .bind(item)
    .bind(pipeline)
    .fetch_optional(db)
    .await?
    .unwrap_or((None, None));
    let last = lane
        .and_then(|l| serde_json::from_str::<Value>(&l).ok())
        .map_or(Value::Null, |l| l["qaRepeat"].clone());
    let same = last["fingerprint"].as_str() == Some(fingerprint) && last["head"].as_str() == head;
    let n = if same {
        last["count"].as_u64().unwrap_or(0) + 1
    } else {
        1
    };
    sqlx::query(
        "UPDATE plan_items SET lane = COALESCE(lane, '{}'::jsonb) || jsonb_build_object('qaRepeat', $2::jsonb)
          WHERE id = $1::uuid",
    )
    .bind(item)
    .bind(json!({ "fingerprint": fingerprint, "head": head, "count": n }).to_string())
    .execute(db)
    .await?;
    let limit = limit
        .and_then(|l| u64::try_from(l).ok())
        .filter(|l| *l > 0)
        .unwrap_or(QA_REPEAT_LIMIT);
    if n < limit {
        return Ok(None);
    }
    let reason = format!(
        "parked: QA failed {n} times in a row with the same findings and no new commit; fix the cause or change the item's scope, then resume"
    );
    set_hold(db, item, QA_PARKED, &reason, None).await?;
    Ok(Some(reason))
}

/// The scope fingerprint #50 compares: the item's detail and acceptance.
const SCOPE: &str = "(SELECT md5(COALESCE(detail, '') || '|' || COALESCE(acceptance::text, ''))
                       FROM plan_items WHERE id = $2::uuid)";

/// #50: remember the item's scope (`metadata.itemScopes`) when it first
/// starts. Kept off `plan_items.lane`, which marks lane state.
///
/// # Errors
/// The database refuses the write.
pub async fn record_scope(db: &PgPool, pipeline: &str, item: &str) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{{itemScopes}}',
                COALESCE(metadata->'itemScopes', '{{}}'::jsonb) || jsonb_build_object($2::text, {SCOPE}))
          WHERE id = $1::uuid AND NOT (COALESCE(metadata->'itemScopes', '{{}}'::jsonb) ? $2::text)"
    )))
    .bind(pipeline)
    .bind(item)
    .execute(db)
    .await?;
    Ok(())
}

/// #50: whether the item's detail or acceptance changed since it started;
/// the new scope is remembered, so one edit restarts the item once.
///
/// # Errors
/// The database refuses the write.
pub async fn scope_changed(db: &PgPool, pipeline: &str, item: &str) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE pipelines SET metadata = jsonb_set(metadata, ARRAY['itemScopes', $2::text], to_jsonb({SCOPE}))
          WHERE id = $1::uuid AND metadata->'itemScopes' ? $2::text
            AND metadata->'itemScopes'->>$2::text IS DISTINCT FROM {SCOPE}"
    )))
    .bind(pipeline)
    .bind(item)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// Record a hold on an item (`kind`: [`DECISION`], [`DEFERRED`] with
/// `until`, [`QA_PARKED`]).
///
/// # Errors
/// The database refuses the write.
pub async fn set_hold(
    db: &PgPool,
    item: &str,
    kind: &str,
    reason: &str,
    until: Option<&str>,
) -> Result<(), sqlx::Error> {
    let block = json!({ "kind": kind, "reason": reason, "until": until,
        "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) });
    sqlx::query(
        "UPDATE plan_items SET lane = COALESCE(lane, '{}'::jsonb) || jsonb_build_object('block', $2::jsonb),
            updated_at = now() WHERE id = $1::uuid",
    )
    .bind(item)
    .bind(block.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Clear an item's hold as it starts.
///
/// # Errors
/// The database refuses the write.
pub async fn clear_hold(db: &PgPool, item: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE plan_items SET lane = lane - 'block' WHERE id = $1::uuid AND lane ? 'block'",
    )
    .bind(item)
    .execute(db)
    .await?;
    Ok(())
}

/// #7: a resume is the user's override: every hold of the run is released
/// (decisions are asked again, deferrals end early, parked QA loops retry).
///
/// # Errors
/// The database refuses the write.
pub async fn release_holds(db: &PgPool, pipeline: &str) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE plan_items SET lane = CASE WHEN lane ? 'state' THEN lane - 'block' || jsonb_build_object('state', 'queued')
                                        ELSE lane - 'block' END, updated_at = now()
          WHERE pipeline_id = $1::uuid AND status = 'pending'
            AND lane->'block'->>'kind' = ANY($2::text[])",
    )
    .bind(pipeline)
    .bind(vec![DECISION, DEFERRED, QA_PARKED, "paused"])
    .execute(db)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, ordinal: i32, status: &str, acceptance: &[&str]) -> PlanItem {
        PlanItem {
            id: id.to_owned(),
            ordinal,
            title: id.to_owned(),
            detail: None,
            acceptance: acceptance.iter().map(|s| (*s).to_owned()).collect(),
            status: status.to_owned(),
            completed: status == "done",
        }
    }

    #[test]
    fn holds_release_by_kind_and_time() {
        let now = Utc::now();
        let later = (now + chrono::Duration::hours(1)).to_rfc3339();
        let earlier = (now - chrono::Duration::hours(1)).to_rfc3339();
        let block = |kind: &str, until: &str| json!({ "block": { "kind": kind, "reason": "r", "until": until } });
        assert_eq!(hold(&block(DEFERRED, &later), now).as_deref(), Some("r"));
        assert_eq!(hold(&block(DEFERRED, &earlier), now), None);
        assert!(hold(&block(DECISION, ""), now).is_some());
        assert!(hold(&block(QA_PARKED, ""), now).is_some());
        assert_eq!(hold(&block("paused", ""), now), None, "lane-only blocks");
        assert_eq!(hold(&Value::Null, now), None);
    }

    #[test]
    fn deferrals_to_the_same_time_wake_the_first_item_in_plan_order() {
        let now = Utc::now();
        let until = |h| (now + chrono::Duration::hours(h)).to_rfc3339();
        let lane = |h| json!({ "block": { "kind": DEFERRED, "reason": "r", "until": until(h) } });
        let items = || {
            vec![
                item("cccccccc", 0, "pending", &[]),
                item("aaaaaaaa", 1, "pending", &[]),
                item("bbbbbbbb", 2, "pending", &[]),
            ]
        };
        let wake = |hours: [i64; 3]| {
            let lanes = items()
                .iter()
                .zip(hours)
                .map(|(i, h)| (i.id.clone(), lane(h)))
                .collect();
            let plan = Plan::new(items(), lanes, &HashMap::new(), &HashSet::new());
            plan.stalled(now).1.unwrap().1
        };
        assert_eq!(wake([2, 2, 2]), "cccccccc");
        assert_eq!(wake([2, 1, 1]), "aaaaaaaa");
        assert_eq!(wake([2, 2, 1]), "bbbbbbbb");
    }

    #[test]
    fn named_prerequisites_and_priority_order() {
        let gate = item(
            "aaaaaaaa-gate",
            0,
            "pending",
            &["bbbbbbbb merged", "cccccccc merged"],
        );
        let p1 = item("bbbbbbbb-p1", 1, "pending", &[]);
        let p2 = item("cccccccc-p2", 2, "pending", &["mentions aaaaaaaa back"]);
        let deps = HashMap::new();
        assert_eq!(
            named(&gate, &[gate.clone(), p1.clone(), p2.clone()], &deps),
            vec![p1.id.clone()]
        );
        // Y → L → X: L (parked, waiting on Y) and Y come before X.
        let x = item("xxxxxxxx", 0, "pending", &[]);
        let l = item("llllllll", 1, "pending", &[]);
        let y = item("yyyyyyyy", 2, "pending", &[]);
        let declared = HashMap::from([(l.id.clone(), vec![y.id.clone()])]);
        let walks = HashSet::from([l.id.clone()]);
        let plan = Plan::new(vec![x, l, y], HashMap::new(), &declared, &walks);
        let order: Vec<&str> = plan
            .pending_in_order()
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(order, ["yyyyyyyy", "llllllll", "xxxxxxxx"]);
        assert_eq!(
            plan.pick(Utc::now()).map(|i| i.id.as_str()),
            Some("yyyyyyyy")
        );
    }
}
