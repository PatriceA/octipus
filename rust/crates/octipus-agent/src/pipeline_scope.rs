//! Owner scope decisions (known issue #39): a decision that closes an item
//! partially rewrites the acceptance QA judges it against and moves the
//! deferred criteria to the item that now owns them. The decision is kept
//! in `pipelines.metadata.scopeDecisions[<item id>]`, so a QA escalation can
//! name the decision its failing criteria conflict with.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::pipeline_walk::PipelineError;
use crate::qa_gate::CriterionVerdict;

type Result<T> = std::result::Result<T, PipelineError>;

fn invalid(m: impl Into<String>) -> PipelineError {
    PipelineError::Invalid(m.into())
}

/// Apply the owner's scope decision `decision` to item `item` of run
/// `pipeline`: its acceptance becomes `keep` (a subset of the current list),
/// the rest is appended to item `defer_to`'s acceptance. Returns the record.
///
/// # Errors
/// [`PipelineError::Invalid`] for an unknown item, a `keep` criterion the
/// item does not hold, an empty decision or deferring to itself; database
/// failures.
pub async fn apply_scope_decision(
    db: &PgPool,
    pipeline: &str,
    item: &str,
    keep: &[String],
    defer_to: &str,
    decision: &str,
) -> Result<Value> {
    if decision.trim().is_empty() {
        return Err(invalid("A scope decision needs the owner's decision text."));
    }
    if item == defer_to {
        return Err(invalid("Deferred criteria must move to another item."));
    }
    let mut tx = db.begin().await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, title, COALESCE(acceptance, '[]'::jsonb)::text FROM plan_items
          WHERE pipeline_id = $1::uuid AND id::text IN ($2, $3) FOR UPDATE",
    )
    .bind(pipeline)
    .bind(item)
    .bind(defer_to)
    .fetch_all(&mut *tx)
    .await?;
    let find = |id: &str| rows.iter().find(|r| r.0 == id);
    let (Some(own), Some(target)) = (find(item), find(defer_to)) else {
        return Err(invalid("Both items must belong to this pipeline."));
    };
    let original: Vec<String> = serde_json::from_str(&own.2).unwrap_or_default();
    if let Some(unknown) = keep.iter().find(|k| !original.contains(k)) {
        return Err(invalid(format!(
            "\"{unknown}\" is not an acceptance criterion of this item."
        )));
    }
    let deferred: Vec<String> = original
        .iter()
        .filter(|c| !keep.contains(c))
        .cloned()
        .collect();
    let mut moved: Vec<String> = serde_json::from_str(&target.2).unwrap_or_default();
    for c in &deferred {
        if !moved.contains(c) {
            moved.push(c.clone());
        }
    }
    for (id, list) in [(item, json!(keep)), (defer_to, json!(moved))] {
        sqlx::query("UPDATE plan_items SET acceptance = $2::jsonb WHERE id = $1::uuid")
            .bind(id)
            .bind(list.to_string())
            .execute(&mut *tx)
            .await?;
    }
    let record = json!({
        "decision": decision.trim(), "kept": keep, "deferred": deferred,
        "deferredTo": defer_to, "deferredToTitle": target.1, "original": original,
        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{scopeDecisions}',
           COALESCE(metadata->'scopeDecisions', '{}'::jsonb) || jsonb_build_object($2::text, $3::jsonb)),
           updated_at = now() WHERE id = $1::uuid",
    )
    .bind(pipeline)
    .bind(item)
    .bind(record.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(record)
}

/// The escalation line naming the owner decision that `issues` conflict
/// with: some failing issue concerns a criterion that decision deferred.
/// `None` when the item has no scope decision or nothing overlaps.
///
/// # Errors
/// Database failures.
pub async fn conflicting_decision(
    db: &PgPool,
    pipeline: &str,
    item: &str,
    issues: &[String],
) -> Result<Option<String>> {
    Ok(scope_conflict(db, pipeline, item, issues, None)
        .await?
        .map(|(note, _)| note))
}

/// [`conflicting_decision`], plus whether the failure concerns only
/// owner-deferred criteria (see [`deferred_only`]): no implementation loop
/// can fix a conflict with the owner's decision, so QA escalates at once.
pub(crate) async fn scope_conflict(
    db: &PgPool,
    pipeline: &str,
    item: &str,
    issues: &[String],
    criteria: Option<&[CriterionVerdict]>,
) -> Result<Option<(String, bool)>> {
    let record: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (metadata->'scopeDecisions'->$2)::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(pipeline)
    .bind(item)
    .fetch_optional(db)
    .await?;
    let Some(record) = record
        .flatten()
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
    else {
        return Ok(None);
    };
    let deferred = strings(&record["deferred"]);
    let lower: Vec<String> = issues.iter().map(|i| i.to_lowercase()).collect();
    let hits: Vec<&str> = deferred
        .iter()
        .copied()
        .filter(|c| {
            let c = c.to_lowercase();
            !c.trim().is_empty()
                && lower
                    .iter()
                    .any(|i| !i.trim().is_empty() && (i.contains(&c) || c.contains(i.as_str())))
        })
        .collect();
    if hits.is_empty() {
        return Ok(None);
    }
    let only = deferred_only(&deferred, &strings(&record["kept"]), issues, criteria);
    Ok(Some((
        format!(
            "These failures conflict with the owner decision \"{}\" ({}), which deferred {} to \"{}\". Continue Anyway accepts that decision.",
            record["decision"].as_str().unwrap_or_default(),
            record["at"].as_str().unwrap_or_default(),
            hits.iter()
                .map(|h| format!("\"{h}\""))
                .collect::<Vec<_>>()
                .join(", "),
            record["deferredToTitle"].as_str().unwrap_or_default(),
        ),
        only,
    )))
}

fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A failure concerns only owner-deferred criteria when the verdict says so
/// explicitly: it has unmet `criteria` entries and each names a deferred
/// criterion exactly, and every issue names a deferred criterion and no
/// criterion the item kept. Anything else (no entries, an unmet kept or
/// unknown criterion, an issue naming none or both) stays on the rework path.
fn deferred_only(
    deferred: &[&str],
    kept: &[&str],
    issues: &[String],
    criteria: Option<&[CriterionVerdict]>,
) -> bool {
    let deferred: Vec<String> = deferred
        .iter()
        .map(|c| norm(c))
        .filter(|c| !c.is_empty())
        .collect();
    let kept: Vec<String> = kept
        .iter()
        .map(|c| norm(c))
        .filter(|c| !c.is_empty())
        .collect();
    let unmet: Vec<String> = criteria
        .unwrap_or_default()
        .iter()
        .filter(|c| !c.met)
        .map(|c| norm(&c.criterion))
        .collect();
    let names = |i: &str, list: &[String]| list.iter().any(|c| i.contains(c.as_str()));
    !unmet.is_empty()
        && unmet.iter().all(|c| deferred.contains(c))
        && !issues.is_empty()
        && issues.iter().all(|i| {
            let i = norm(i);
            names(&i, &deferred) && !names(&i, &kept)
        })
}

/// Whether the newest QA attempt failed on the same clean tree, with the
/// same criteria count, as the one before it: another implementation loop
/// would judge the same work again, so the run escalates instead. A first
/// failure that only concerns owner-deferred criteria escalates without
/// this ledger check (`scope_conflict`).
#[must_use]
pub fn unchanged_failure(ledger: &[crate::qa_gate::QaAttempt]) -> bool {
    let [.., before, last] = ledger else {
        return false;
    };
    let clean = |h: &Option<String>| h.as_deref().is_some_and(|h| !h.contains(' '));
    !before.passed
        && !last.passed
        && clean(&last.head)
        && last.head == before.head
        && last.criteria_total == before.criteria_total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qa_gate::QaAttempt;

    fn attempt(passed: bool, head: Option<&str>, total: usize) -> QaAttempt {
        QaAttempt {
            attempt: 1,
            passed,
            criteria_met: 0,
            criteria_total: total,
            issues: 1,
            head: head.map(str::to_owned),
        }
    }

    fn entry(criterion: &str, met: bool) -> CriterionVerdict {
        CriterionVerdict {
            criterion: criterion.into(),
            met,
            evidence: "e".into(),
        }
    }

    #[test]
    fn only_explicitly_deferred_failures_skip_rework_issue39() {
        let (deferred, kept) = (["broken path"], ["works"]);
        let issues = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let only = |i: &[&str], c: Option<&[CriterionVerdict]>| {
            deferred_only(&deferred, &kept, &issues(i), c)
        };
        let explicit = [entry("works", true), entry("Broken  Path", false)];
        assert!(only(&["The broken path still fails"], Some(&explicit)));
        // No explicit classification: ambiguous, rework.
        assert!(!only(&["The broken path still fails"], None));
        assert!(!only(
            &["The broken path still fails"],
            Some(&[entry("works", true)])
        ));
        // A finding naming both a deferred and a kept criterion is mixed.
        assert!(!only(&["broken path and works both fail"], Some(&explicit)));
        // An issue naming no criterion, or a blank one, is ambiguous.
        assert!(!only(
            &["broken path fails", "clippy fails"],
            Some(&explicit)
        ));
        assert!(!only(&["broken path fails", ""], Some(&explicit)));
        assert!(!only(&[], Some(&explicit)));
        // An unmet kept or unknown criterion keeps the rework path.
        let kept_unmet = [entry("works", false), entry("broken path", false)];
        assert!(!only(&["broken path fails"], Some(&kept_unmet)));
        let unknown = [entry("broken path", false), entry("docs", false)];
        assert!(!only(&["broken path fails"], Some(&unknown)));
    }

    #[test]
    fn only_a_repeat_failure_on_the_same_clean_tree_counts_issue39() {
        let a = attempt(false, Some("3bbb4c1"), 2);
        assert!(unchanged_failure(&[a.clone(), a.clone()]));
        assert!(!unchanged_failure(std::slice::from_ref(&a)));
        assert!(!unchanged_failure(&[
            a.clone(),
            attempt(false, Some("abc1234"), 2)
        ]));
        assert!(!unchanged_failure(&[
            a.clone(),
            attempt(false, Some("3bbb4c1"), 1)
        ]));
        let dirty = attempt(false, Some("3bbb4c1 plus uncommitted changes"), 2);
        assert!(!unchanged_failure(&[dirty.clone(), dirty]));
        assert!(!unchanged_failure(&[
            a.clone(),
            attempt(true, Some("3bbb4c1"), 2)
        ]));
        assert!(!unchanged_failure(&[
            attempt(false, None, 2),
            attempt(false, None, 2)
        ]));
    }
}
