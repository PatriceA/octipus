//! The pipeline walker's stop paths after a stage reply (item 3c-5c), ported
//! from `pipeline-environment.ts`, `pipeline-budget.ts`, `runStepNode` and
//! `pipelineRepository.applyItemEdits` / `settleUserDecision`: what a
//! structured handoff, the worker's side-effect counters or a failure message
//! say about whether the stage may complete, and the store writes those
//! paths need. The walker (`pipeline_walk.rs`) decides where each one leads.

use crate::pipeline_walk::undisturbed;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::handoff::StructuredHandoff;
use crate::pipeline_walk::{NodeRow, PlanItem};
use crate::text::{JsRegex, js_tail, js_trim};

/// The side-effect counters a stage worker reports (`SideEffectCounters`),
/// as far as the stop paths read them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageCounters {
    /// Tool actions whose outcome is unknown (`uncertainActionIds`).
    pub uncertain_action_ids: Vec<String>,
    /// Commands refused by Octipus policy (`policyRefusals`).
    pub policy_refusals: Vec<String>,
    pub permission_denials: u32,
    pub commands_run: u32,
    /// The stage's workspace snapshot could see its files (`onObserved`):
    /// passing evidence survives a read-only stage only then.
    pub workspace_observed: bool,
    /// Model calls the worker made (known issue #15); `None` when the
    /// effect does not count them.
    pub model_calls: Option<u32>,
    /// The stage's usage by token class and its cost (known issue #19).
    pub usage: Option<crate::pipeline_budget::TokenClasses>,
}

/// `stageEnvironmentReason`: the reply's last 4,000 UTF-16 units when it
/// names a missing toolchain or service, else `None`.
#[must_use]
pub fn stage_environment_reason(text: &str) -> Option<String> {
    static RE: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(
            r"Could not create parent directory for lock file[^\r\n]*\.gradle\b|(?:\.gradle|\.android)[^\r\n]*(?:Read-only file system|Permission denied)|(?:go|pnpm|docker|staticcheck|govulncheck):\s*(?:command not found|not found|no such file or directory|Kommando nicht gefunden)|(?:\.local/go/bin/go|/var/run/docker\.sock).{0,100}(?:not found|no such file|nicht gefunden)|(?:ECONNREFUSED|connection refused).{0,80}(?:localhost|127\.0\.0\.1|::1):(?:5432|5433|5443|25433)\b|Cannot connect to (?:the )?Docker daemon|Executable doesn't exist at .{0,180}ms-playwright|Scorer environment:|ENVIRONMENT BLOCKED:",
            "i",
        )
    });
    RE.test(text).then(|| js_tail(text, 4000).to_owned())
}

/// `stagePolicyRepairReason`: a policy repair report is not a question a
/// user can fix by answering again.
#[must_use]
pub fn stage_policy_repair_reason(
    handoff: Option<&StructuredHandoff>,
    counters: &StageCounters,
) -> Option<String> {
    static POLICY: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new("policy|permission|credential.flow|binding", "i"));
    static REPAIR: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(
            "repair|reconcil|enforcement|no (?:new|additional|further) user (?:scope )?(?:approval|decision)",
            "i",
        )
    });
    let handoff = handoff?;
    if let Some(policy) = &handoff.blocked_on_policy {
        return Some(policy.clone());
    }
    let question = handoff
        .blocked_on_decision
        .as_ref()
        .map(|d| d.question.as_str())
        .filter(|q| !q.is_empty())?;
    if !counters.policy_refusals.is_empty() {
        return Some(counters.policy_refusals.join("; "));
    }
    if counters.permission_denials > 0 {
        return Some(question.to_owned());
    }
    (POLICY.test(question) && REPAIR.test(question)).then(|| question.to_owned())
}

/// A decision the stage is blocked on: only the declared `blockedOnDecision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDecision {
    pub item_id: String,
    pub question: String,
    pub options: Option<Vec<String>>,
}

/// `pendingDecision` in `runStepNode`. Known issue #2 (deviation from Node,
/// which promotes an `openQuestions` entry naming another open decision
/// item to a blocking decision): only an explicit, structured
/// `blockedOnDecision` pauses; `openQuestions` stay informational notes.
#[must_use]
pub fn pending_decision(handoff: Option<&StructuredHandoff>) -> Option<PendingDecision> {
    let d = handoff?.blocked_on_decision.as_ref()?;
    Some(PendingDecision {
        item_id: d.item_id.clone(),
        question: d.question.clone(),
        options: d.options.clone(),
    })
}

/// The answer the user already recorded for decision item `item_id` (an
/// id or its prefix) in `metadata.userDecisions`, newest first (#2: an
/// answered decision is never asked again).
#[must_use]
pub fn recorded_decision<'a>(metadata: &'a Value, item_id: &str) -> Option<&'a Value> {
    metadata
        .get("userDecisions")
        .and_then(Value::as_array)?
        .iter()
        .rev()
        .find(|d| {
            d.get("itemId")
                .and_then(Value::as_str)
                .is_some_and(|i| !item_id.is_empty() && i.starts_with(item_id))
                && d.get("response")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !js_trim(r).is_empty())
        })
}

/// Whether an answer leaves the decision open (`runStepNode`): unanswered,
/// blank, a deferral word, or a bare "approve" to a free-text question.
#[must_use]
pub fn decision_declined(approved: bool, response: Option<&str>, has_options: bool) -> bool {
    static DEFER: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new("^(pause|cancel|defer|not now)$", "i"));
    static APPROVE: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new("^approved?$", "i"));
    let r = js_trim(response.unwrap_or_default());
    !approved || r.is_empty() || DEFER.test(r) || (!has_options && APPROVE.test(r))
}

/// `replyAnswer` (approval-manager.ts): a typed reply as approve / deny.
#[must_use]
pub fn reply_answer(message: &str) -> Option<bool> {
    static TAIL: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new("[.!]+$", ""));
    static RES: std::sync::LazyLock<[(JsRegex, bool); 4]> = std::sync::LazyLock::new(|| {
        [
            (
                JsRegex::new(
                    r"^(approve|approved|yes|y|go\s*ahead|proceed|confirm|accept|lgtm|ship\s*it)$",
                    "i",
                ),
                true,
            ),
            (
                JsRegex::new(
                    r"^(deny|denied|reject|rejected|no|n|stop|cancel|abort|don'?t)$",
                    "i",
                ),
                false,
            ),
            (
                JsRegex::new(
                    r"^(yes|yep|yeah|approve|approved|lgtm|go\s*ahead|proceed)\b",
                    "i",
                ),
                true,
            ),
            (
                JsRegex::new(r"^(no|nope|deny|denied|reject|rejected|don'?t)\b", "i"),
                false,
            ),
        ]
    });
    let t = js_trim(message);
    let t = match TAIL.find(t) {
        Some(m) => js_trim(&t[..m.start()]),
        None => t,
    };
    RES.iter().find(|(re, _)| re.test(t)).map(|(_, v)| *v)
}

/// A JavaScript number as JSON: integral values without a fraction (`80`,
/// never `80.0`), so `jsonb` stores what Node stores.
fn js_number(n: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)] // checked integral and in range
    if n.fract() == 0.0 && n.abs() < 9e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `pipelineBudget`: the pool, what was spent and a projection from the
/// items this run completed (key order as Node writes it).
#[must_use]
#[allow(clippy::cast_precision_loss)] // token counts stay far below 2^53
pub fn pipeline_budget(
    metadata: &Value,
    nodes: &[NodeRow],
    items: &[PlanItem],
    default_pool: i64,
) -> Value {
    let pool = metadata
        .get("tokenBudget")
        .and_then(Value::as_f64)
        .unwrap_or(default_pool as f64);
    let spent: i64 = nodes.iter().map(|n| n.tokens_used).sum();
    let spent = spent as f64;
    let by_item = metadata
        .get("tokensByItem")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let completed: Vec<f64> = items
        .iter()
        .filter(|i| i.status == "done")
        .filter_map(|i| by_item.get(&i.id).and_then(Value::as_f64))
        .collect();
    let remaining = items
        .iter()
        .filter(|i| i.status != "done" && i.status != "skipped")
        .count();
    let projected = (!completed.is_empty()).then(|| {
        (completed.iter().sum::<f64>() / completed.len() as f64 * remaining as f64).ceil()
    });
    json!({
        "projectionExceedsPool": pool > 0.0 && projected.is_some_and(|p| spent + p > pool),
        "pool": js_number(pool),
        "spent": js_number(spent),
        "percent": if pool > 0.0 { js_number(spent / pool * 100.0) } else { Value::Null },
        "remainingItems": remaining,
        "projectedRemainingTokens": projected.map_or(Value::Null, js_number),
        "projectionBasis": if completed.is_empty() {
            "Insufficient completed-item evidence".to_owned()
        } else {
            format!("{} completed items in this run", completed.len())
        },
        "exhausted": pool > 0.0 && spent >= pool,
        "warning": pool > 0.0 && spent >= pool * 0.8,
        "byItem": by_item,
    })
}

/// `Math.round` for the non-negative percentages the budget prompts print.
#[must_use]
pub fn js_round(v: Option<f64>) -> i64 {
    #[allow(clippy::cast_possible_truncation)] // a percentage
    {
        (v.unwrap_or(0.0) + 0.5).floor() as i64
    }
}

/// `clearSettledEnvironmentBlock`: drop an environment block whose item is
/// finished.
async fn clear_settled_environment_block(
    tx: &mut sqlx::PgConnection,
    pipeline_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE pipelines SET metadata = metadata - 'environmentBlock'
          WHERE id = $1::uuid AND metadata ? 'environmentBlock'
            AND EXISTS (SELECT 1 FROM plan_items WHERE plan_items.pipeline_id = pipelines.id
              AND plan_items.id::text = pipelines.metadata->'environmentBlock'->>'itemId'
              AND plan_items.status IN ('done', 'skipped'))",
    )
    .bind(pipeline_id)
    .execute(tx)
    .await?;
    Ok(())
}

fn ids(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `pipelineRepository.applyItemEdits`: apply the plan edits queued while
/// the run was walking (`metadata.pendingItemEdits`, validated when queued)
/// in one transaction, renumber the items, move the edits to
/// `itemEditHistory` and drop a deferral or environment block they settle.
///
/// # Errors
/// A database error, or an `add` whose `beforeItemId` names no item.
pub async fn apply_item_edits(db: &PgPool, pipeline_id: &str) -> Result<(), String> {
    let (db, id) = (db.clone(), pipeline_id.to_owned());
    undisturbed(async move { apply_item_edits_tx(&db, &id).await }).await
}

#[allow(clippy::too_many_lines)] // one port of one repository method
async fn apply_item_edits_tx(db: &PgPool, pipeline_id: &str) -> Result<(), String> {
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let meta: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(metadata, '{}'::jsonb)::text FROM pipelines WHERE id = $1::uuid FOR UPDATE",
    )
    .bind(pipeline_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut metadata: serde_json::Map<String, Value> = meta
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or_default();
    let edits = metadata
        .get("pendingItemEdits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if edits.is_empty() {
        return Ok(());
    }
    let mut order: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(pipeline_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for edit in &edits {
        let evidence = edit.get("evidence").and_then(Value::as_str);
        for id in ids(edit.get("skip")) {
            sqlx::query(
                "UPDATE plan_items SET status = 'skipped', result = $3, updated_at = now()
                  WHERE pipeline_id = $1::uuid AND id::text = $2 AND status IN ('pending', 'running', 'failed')",
            )
            .bind(pipeline_id)
            .bind(&id)
            .bind(evidence)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        for id in ids(edit.get("reopen")) {
            sqlx::query(
                "UPDATE plan_items SET status = 'pending', error = NULL, completed_at = NULL, updated_at = now()
                  WHERE pipeline_id = $1::uuid AND id::text = $2",
            )
            .bind(pipeline_id)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        for patch in edit
            .get("update")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            sqlx::query(
                "UPDATE plan_items SET
                    title = CASE WHEN $3::jsonb ? 'title' THEN $3::jsonb->>'title' ELSE title END,
                    detail = CASE WHEN $3::jsonb ? 'detail' THEN $3::jsonb->>'detail' ELSE detail END,
                    acceptance = CASE WHEN $3::jsonb ? 'acceptance' THEN $3::jsonb->'acceptance' ELSE acceptance END,
                    depends_on = CASE WHEN $3::jsonb ? 'dependsOn' THEN $3::jsonb->'dependsOn' ELSE depends_on END,
                    touches = CASE WHEN $3::jsonb ? 'touches' THEN NULLIF($3::jsonb->'touches', 'null'::jsonb) ELSE touches END,
                    parallel = CASE WHEN $3::jsonb ? 'parallel' THEN $3::jsonb->>'parallel' ELSE parallel END,
                    -- #45: an explicit `auto` also clears the conflict requeue.
                    lane = CASE WHEN $3::jsonb->>'parallel' = 'auto' THEN lane - 'serial' - 'holding' ELSE lane END,
                    updated_at = now()
                  WHERE pipeline_id = $1::uuid AND id::text = $2",
            )
            .bind(pipeline_id)
            .bind(patch.get("id").and_then(Value::as_str))
            .bind(patch.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        if let Some(wanted) = edit.get("order").map(|o| ids(Some(o))) {
            // `edit.order.map(find)` then the rest: an unknown id is dropped.
            let mut next: Vec<String> = wanted
                .iter()
                .filter(|id| order.contains(id))
                .cloned()
                .collect();
            next.extend(order.iter().filter(|id| !wanted.contains(id)).cloned());
            order = next;
        }
        for add in edit
            .get("add")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let position = match add.get("beforeItemId").and_then(Value::as_str) {
                Some(before) => order
                    .iter()
                    .position(|id| id == before)
                    .ok_or_else(|| format!("Unknown insertion target: {before}"))?,
                None => order.len(),
            };
            let detail = add.get("detail").and_then(Value::as_str).or(evidence);
            let created: String = sqlx::query_scalar(
                "INSERT INTO plan_items (pipeline_id, ordinal, title, detail, acceptance, depends_on, touches, parallel)
                 VALUES ($1::uuid, $2, $3::jsonb->>'title', $4, $3::jsonb->'acceptance',
                         COALESCE($3::jsonb->'dependsOn', '[]'::jsonb), NULLIF($3::jsonb->'touches', 'null'::jsonb),
                         COALESCE($3::jsonb->>'parallel', 'auto'))
                 RETURNING id::text",
            )
            .bind(pipeline_id)
            .bind(i32::try_from(order.len()).unwrap_or(i32::MAX))
            .bind(add.to_string())
            .bind(detail)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            order.insert(position, created);
        }
    }
    for (index, id) in order.iter().enumerate() {
        sqlx::query("UPDATE plan_items SET ordinal = $2 WHERE id::text = $1")
            .bind(id)
            .bind(i32::try_from(index).unwrap_or(i32::MAX))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    metadata.remove("pendingItemEdits");
    let deferred = metadata.get("deferredItemId").map(crate::text::js_string);
    let touched = edits.iter().any(|edit| {
        let mut all = ids(edit.get("reopen"));
        all.extend(
            edit.get("update")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|u| u.get("id").and_then(Value::as_str).map(str::to_owned)),
        );
        all.extend(ids(edit.get("skip")));
        // `String(metadata.deferredItemId)`: "undefined" matches no id.
        all.iter()
            .any(|id| Some(id.as_str()) == deferred.as_deref())
    });
    if touched {
        for key in [
            "resumeAfter",
            "deferredItemId",
            "deferredReason",
            "deferredWakeError",
        ] {
            metadata.remove(key);
        }
    }
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let mut history = metadata
        .get("itemEditHistory")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    history.extend(edits.iter().map(|edit| {
        let mut e = edit.as_object().cloned().unwrap_or_default();
        e.insert("appliedAt".to_owned(), json!(now));
        Value::Object(e)
    }));
    metadata.insert("itemEditHistory".to_owned(), Value::Array(history));
    sqlx::query(
        "UPDATE pipelines SET metadata = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .bind(Value::Object(metadata).to_string())
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if edits.iter().any(|edit| !ids(edit.get("skip")).is_empty()) {
        clear_settled_environment_block(&mut tx, pipeline_id)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// `pipelineRepository.settleUserDecision`: record the answer, but only for
/// the decision still pending on a running pipeline; the decision item stays
/// open (only the execution loop completes work).
///
/// # Errors
/// A database error.
pub async fn settle_user_decision(
    db: &PgPool,
    pipeline_id: &str,
    decision: &Value,
) -> sqlx::Result<bool> {
    settle_shown_decision(db, pipeline_id, decision, None).await
}

/// [`settle_user_decision`]; `shown` is the prompt the walker published
/// (#9): the answer settles only while that same prompt is open.
///
/// # Errors
/// A database error.
pub(crate) async fn settle_shown_decision(
    db: &PgPool,
    pipeline_id: &str,
    decision: &Value,
    shown: Option<&Value>,
) -> sqlx::Result<bool> {
    let (db, id) = (db.clone(), pipeline_id.to_owned());
    let (decision, shown) = (decision.clone(), shown.cloned());
    undisturbed(async move { settle_shown_decision_tx(&db, &id, &decision, shown.as_ref()).await })
        .await
}

async fn settle_shown_decision_tx(
    db: &PgPool,
    pipeline_id: &str,
    decision: &Value,
    shown: Option<&Value>,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status::text, COALESCE(metadata, '{}'::jsonb)::text FROM pipelines WHERE id = $1::uuid FOR UPDATE",
    )
    .bind(pipeline_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, meta)) = row else {
        return Ok(false);
    };
    if status != "running" && status != "awaiting_approval" {
        return Ok(false);
    }
    let meta: Value = serde_json::from_str(&meta).unwrap_or_else(|_| json!({}));
    let pending = &meta["pendingDecision"];
    if ["itemId", "blockedItemId", "nodeKey", "attemptId"]
        .iter()
        .any(|k| pending.get(*k) != decision.get(*k))
    {
        return Ok(false);
    }
    // #9: the answer is to the prompt shown; a newer question on the same
    // item replaced it.
    let open = &meta["openDecisions"][pending["itemId"].as_str().unwrap_or_default()];
    if shown.is_some_and(|shown| {
        [pending, open]
            .iter()
            .filter(|r| r.is_object())
            .any(|r| PROMPT_IDENTITY.iter().any(|k| r.get(*k) != shown.get(*k)))
    }) {
        return Ok(false);
    }
    // #9: the answer is to the prompt as published; an item edited or
    // queued for skipping since then withdraws it instead.
    if skip_queued(&meta, pending) || !decision_item_current(&mut tx, pipeline_id, pending).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE pipelines SET status = 'running', summary = 'User decision recorded; continuing the saved stage.', updated_at = now(),
            metadata = jsonb_set((metadata - 'pendingDecision') #- ARRAY['openDecisions', $2::jsonb->>'itemId'], '{userDecisions}',
              (CASE WHEN jsonb_typeof(metadata->'userDecisions') = 'array' THEN metadata->'userDecisions' ELSE '[]'::jsonb END)
                || jsonb_build_array($2::jsonb))
          WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .bind(decision.to_string())
    .execute(&mut *tx)
    .await?;
    clear_settled_environment_block(&mut tx, pipeline_id).await?;
    tx.commit().await?;
    Ok(true)
}

/// #9: the fields that make an open decision record the prompt a user saw.
pub(crate) const PROMPT_IDENTITY: [&str; 7] = [
    "itemId",
    "blockedItemId",
    "nodeKey",
    "attemptId",
    "question",
    "options",
    "itemRevision",
];

/// #9: a queued plan edit (`pendingItemEdits`) skips the decision item or
/// the item blocked on it of `record`.
pub(crate) fn skip_queued(meta: &Value, record: &Value) -> bool {
    let edits = meta["pendingItemEdits"].as_array();
    ["itemId", "blockedItemId"]
        .iter()
        .filter_map(|k| record.get(*k).filter(|v| v.is_string()))
        .any(|item| {
            edits.is_some_and(|edits| {
                edits
                    .iter()
                    .any(|e| e["skip"].as_array().is_some_and(|s| s.contains(item)))
            })
        })
}

/// #9: the decision item of `record` is still open and reads as it did
/// when the prompt was published (`itemRevision`; a record written before
/// revisions existed checks the status only), and the item blocked on it
/// is not done or skipped either. The share lock keeps an edit or an
/// applied skip from landing before the caller commits.
///
/// # Errors
/// A database error.
pub(crate) async fn decision_item_current(
    tx: &mut sqlx::PgConnection,
    pipeline_id: &str,
    record: &Value,
) -> sqlx::Result<bool> {
    let mut ids: Vec<&str> = ["itemId", "blockedItemId"]
        .iter()
        .filter_map(|k| record.get(*k).and_then(Value::as_str))
        .collect();
    ids.dedup();
    // Same revision expression as `control::item_text`; the revision is
    // the decision item's only.
    let current: Vec<bool> = sqlx::query_scalar(
        "SELECT status::text NOT IN ('done', 'skipped')
                AND (id::text <> $1 OR $3::text IS NULL
                     OR md5(concat_ws(chr(31), title, detail, acceptance::text)) = $3)
           FROM plan_items WHERE id::text = ANY($4) AND pipeline_id = $2::uuid FOR SHARE",
    )
    .bind(record.get("itemId").and_then(Value::as_str))
    .bind(pipeline_id)
    .bind(record.get("itemRevision").and_then(Value::as_str))
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    Ok(!ids.is_empty() && current.len() == ids.len() && current.iter().all(|c| *c))
}

/// `providerResetAt`: the reset time a quota message names, as an ISO
/// timestamp.
#[must_use]
pub fn provider_reset_at(message: &str) -> Option<String> {
    static AT: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(r"(?:try again at|resets? at)\s+(.+?)(?:\n|$)", "i")
    });
    // ponytail: RFC 3339 only; Date.parse also reads free-form dates such as
    // "Oct 27th, 2026 9:20 AM" (octipus-tools' copy has the same ceiling).
    let text = AT.group(message, 1)?.trim_end_matches(['.', '!']);
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|d| {
        d.with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    })
}

/// Waits for a provider's usage limit without a completed stage before the run
/// stays paused: hourly tries for a week, the longest limit known, and a day.
const MOST_QUOTA_WAITS: u64 = 200;

pub(crate) const WAITED_TOO_OFTEN: &str =
    "It has waited too often to try again by itself: resume it when the limit is over.";

/// The metadata that wakes a run which only a usage limit stopped, at `until`;
/// `None` once it has waited too often. `quotaWait` marks that resume as going
/// on with the same work; `quotaWaits` counts up until a stage completes.
#[must_use]
pub(crate) fn quota_wake(metadata: &serde_json::Value, until: &str) -> Option<serde_json::Value> {
    let waits = metadata["quotaWaits"].as_u64().unwrap_or(0) + 1;
    (waits <= MOST_QUOTA_WAITS).then(
        || serde_json::json!({ "resumeAfter": until, "quotaWait": true, "quotaWaits": waits }),
    )
}

/// "It resumes by itself at 2026-01-31 14:05 UTC."
#[must_use]
pub(crate) fn resumes_at(until: &str) -> String {
    match (until.get(..10), until.get(11..16)) {
        (Some(day), Some(time)) => format!("It resumes by itself at {day} {time} UTC."),
        _ => format!("It resumes by itself at {until}."),
    }
}

/// When a run paused on a usage limit goes on: a minute after the reset the
/// provider reported, else in an hour.
#[must_use]
pub(crate) fn quota_resume_at(
    resets_at: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let reported = resets_at
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc))
        // A reset weeks away is a misread, not a limit.
        .filter(|at| *at > now && *at - now < chrono::TimeDelta::days(8));
    let at = reported.unwrap_or_else(|| now + chrono::TimeDelta::hours(1));
    (at + chrono::TimeDelta::minutes(1))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `coordinatorCriterion`: an acceptance criterion about the visible work
/// plan, which only the coordinator can satisfy.
#[must_use]
pub fn coordinator_criterion(criterion: &str) -> bool {
    static PLAN: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(r"(?:visible|work)[ -]?plan|update_work_plan", "i")
    });
    static STATUS: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(r"\b(?:working|pending|done|blocked|skipped)\b", "i")
    });
    PLAN.test(criterion) && STATUS.test(criterion)
}

/// `coordinatorCriterionSatisfied`: the step the criterion names (by id, or
/// by an unambiguous 8-character prefix) has the status it names.
#[must_use]
pub fn coordinator_criterion_satisfied(criterion: &str, steps: &[(String, String)]) -> bool {
    static ID: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new(r"\bg\d+\b|[a-f0-9]{8}(?:-[a-f0-9-]{27,})?", "i"));
    static STATUS: std::sync::LazyLock<JsRegex> = std::sync::LazyLock::new(|| {
        JsRegex::new(r"\b(working|pending|done|blocked|skipped)\b", "i")
    });
    static PREFIX: std::sync::LazyLock<JsRegex> =
        std::sync::LazyLock::new(|| JsRegex::new(r"^[a-f0-9]{8}$", "i"));
    let (Some(id), Some(status)) = (ID.group(criterion, 0), STATUS.group(criterion, 0)) else {
        return false;
    };
    let status = status.to_lowercase();
    let exact: Vec<_> = steps.iter().filter(|(s, _)| s == id).collect();
    let matches = if !exact.is_empty() {
        exact
    } else if PREFIX.test(id) {
        steps.iter().filter(|(s, _)| s.starts_with(id)).collect()
    } else {
        Vec::new()
    };
    matches.len() == 1 && matches[0].1 == status
}

/// `workPlanRepository.read`: the session's visible work plan, as
/// `(revision, [(step id, status)])` of its current plan.
///
/// # Errors
/// The session is not the user's (`Session not found`), the stored plan does
/// not parse, or the database fails.
pub async fn read_work_plan_steps(
    db: &PgPool,
    session_id: &str,
    user_id: &str,
) -> Result<(u64, Vec<(String, String)>), String> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(stored) = row else {
        return Err("Session not found".into());
    };
    let stored: Option<Value> = stored.and_then(|t| serde_json::from_str(&t).ok());
    let state = crate::work_plan::WorkPlanState::from_stored(stored.as_ref())?;
    let steps = state
        .current
        .map(|p| {
            p.steps
                .into_iter()
                .map(|s| (s.id, s.status.as_str().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    Ok((state.revision, steps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::HandoffDecision;

    #[test]
    fn queued_skip_withdraws_only_matching_decisions_issue9() {
        let record = json!({"itemId": "decision", "blockedItemId": "work"});
        for item in ["decision", "work"] {
            assert!(skip_queued(
                &json!({"pendingItemEdits": [{"skip": []}, {"skip": [item]}]}),
                &record,
            ));
        }
        for meta in [
            json!({}),
            json!({"pendingItemEdits": []}),
            json!({"pendingItemEdits": [{"skip": "decision"}, {"skip": ["other", null]}]}),
        ] {
            assert!(!skip_queued(&meta, &record), "{meta}");
        }
        assert!(!skip_queued(
            &json!({"pendingItemEdits": [{"skip": [null]}]}),
            &json!({"itemId": "decision", "blockedItemId": null}),
        ));
    }

    #[test]
    fn coordinator_criteria_name_a_visible_plan_step_and_status() {
        assert!(coordinator_criterion("Visible plan step g01 is done"));
        assert!(coordinator_criterion("update_work_plan marks g3 working"));
        assert!(!coordinator_criterion("the work plan is clear"));
        assert!(!coordinator_criterion("tests are done"));
        let steps = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
        };
        let one = steps(&[("g01", "done"), ("g02", "pending")]);
        assert!(coordinator_criterion_satisfied(
            "visible plan g01 DONE",
            &one
        ));
        assert!(!coordinator_criterion_satisfied(
            "visible plan g02 done",
            &one
        ));
        assert!(!coordinator_criterion_satisfied(
            "visible plan g09 done",
            &one
        ));
        assert!(!coordinator_criterion_satisfied("visible plan done", &one));
        // An 8-hex prefix matches one step; two candidates match none.
        let ids = steps(&[("abcdef12-0000", "done"), ("abcdef12-1111", "done")]);
        assert!(!coordinator_criterion_satisfied(
            "work plan abcdef12 done",
            &ids
        ));
        assert!(coordinator_criterion_satisfied(
            "work plan abcdef12 done",
            &ids[..1]
        ));
    }

    fn item(id: &str, title: &str, status: &str) -> PlanItem {
        PlanItem {
            id: id.into(),
            ordinal: 0,
            title: title.into(),
            detail: None,
            acceptance: Vec::new(),
            status: status.into(),
            completed: false,
        }
    }

    #[test]
    fn environment_reasons_match_node() {
        for hit in [
            "docker: command not found",
            "error: connect ECONNREFUSED 127.0.0.1:5432",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock",
            "ENVIRONMENT BLOCKED: cargo missing",
            "Executable doesn't exist at /home/x/.cache/ms-playwright/chromium",
        ] {
            assert!(stage_environment_reason(hit).is_some(), "{hit}");
        }
        for miss in [
            "cargo test failed",
            "go: downloading x",
            "connection refused by peer",
        ] {
            assert!(stage_environment_reason(miss).is_none(), "{miss}");
        }
        let long = format!("{}ENVIRONMENT BLOCKED: x", "a".repeat(5000));
        assert_eq!(stage_environment_reason(&long).unwrap().len(), 4000);
    }

    #[test]
    fn policy_repair_needs_policy_words_or_counters() {
        let ask = |q: &str| StructuredHandoff {
            blocked_on_decision: Some(HandoffDecision {
                item_id: "x".into(),
                question: q.into(),
                options: None,
            }),
            ..StructuredHandoff::default()
        };
        let none = StageCounters::default();
        assert_eq!(stage_policy_repair_reason(None, &none), None);
        let plain = ask("Which colour?");
        assert_eq!(stage_policy_repair_reason(Some(&plain), &none), None);
        let denied = StageCounters {
            permission_denials: 1,
            ..StageCounters::default()
        };
        assert_eq!(
            stage_policy_repair_reason(Some(&plain), &denied).as_deref(),
            Some("Which colour?")
        );
        let worded = ask("The permission binding needs repair");
        assert!(stage_policy_repair_reason(Some(&worded), &none).is_some());
        let policy = StructuredHandoff {
            blocked_on_policy: Some("docker refused".into()),
            ..StructuredHandoff::default()
        };
        assert_eq!(
            stage_policy_repair_reason(Some(&policy), &none).as_deref(),
            Some("docker refused")
        );
    }

    /// Known issue #2: an `openQuestions` entry naming an open decision item
    /// is a note, never a pause; only `blockedOnDecision` pauses, and a
    /// recorded answer is found by the decision item's id or prefix.
    #[test]
    fn referenced_decisions_need_an_open_decision_item() {
        let h = |q: &str| StructuredHandoff {
            open_questions: vec![q.into()],
            ..StructuredHandoff::default()
        };
        assert_eq!(
            pending_decision(Some(&h("blocked on user decision 1234abcd"))),
            None
        );
        let meta = json!({ "userDecisions": [
            { "itemId": "1234abcd-0000-4000-8000-000000000001", "response": "  " },
            { "itemId": "1234abcd-0000-4000-8000-000000000001", "response": "blue" },
            { "itemId": "99999999-0000-4000-8000-000000000001", "response": "red" },
        ] });
        assert_eq!(
            recorded_decision(&meta, "1234abcd").and_then(|d| d["response"].as_str()),
            Some("blue")
        );
        assert!(recorded_decision(&meta, "").is_none());
        assert!(recorded_decision(&json!({}), "1234abcd").is_none());
    }

    #[test]
    fn declines_and_replies() {
        assert!(decision_declined(false, Some("blue"), false));
        assert!(decision_declined(true, Some("  "), false));
        assert!(decision_declined(true, Some("Not now"), true));
        assert!(decision_declined(true, Some("approve"), false));
        assert!(!decision_declined(true, Some("approve"), true));
        assert!(!decision_declined(true, Some("blue"), false));
        assert_eq!(reply_answer("Approve"), Some(true));
        assert_eq!(reply_answer("yes, go."), Some(true));
        assert_eq!(reply_answer("Pause"), None);
        assert_eq!(reply_answer("no!"), Some(false));
    }

    #[test]
    fn budget_matches_node_shape() {
        let node = |t: i64| NodeRow {
            id: String::new(),
            node_key: String::new(),
            kind: "step".into(),
            name: String::new(),
            role: String::new(),
            requires_approval: false,
            ordinal: 0,
            visits: 0,
            tokens_used: t,
            max_tokens: None,
        };
        let items = [item("a", "a", "done"), item("b", "b", "pending")];
        let b = pipeline_budget(
            &json!({ "tokenBudget": 1000, "tokensByItem": { "a": 450 } }),
            &[node(400), node(400)],
            &items,
            0,
        );
        assert_eq!(
            b.to_string(),
            r#"{"projectionExceedsPool":true,"pool":1000,"spent":800,"percent":80,"remainingItems":1,"projectedRemainingTokens":450,"projectionBasis":"1 completed items in this run","exhausted":false,"warning":true,"byItem":{"a":450}}"#
        );
        let unset = pipeline_budget(&json!({}), &[], &items, 0);
        assert_eq!(unset["percent"], Value::Null);
        assert_eq!(js_round(Some(79.5)), 80);
    }
}
