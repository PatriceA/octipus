//! Known issue #19: what a pipeline's budget counts, in token classes and
//! money, how it compares with the coordinating session's spend, and the
//! budget policy (a token guard, a money cap or an explicit "no limit").

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

/// One stage worker's usage by token class, and its estimated cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TokenClasses {
    pub input: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub output: i64,
    /// Estimated cost in the model registry's currency (USD).
    pub cost: f64,
}

// ponytail: cost is a sum of finite registry prices, never NaN.
impl Eq for TokenClasses {}

impl TokenClasses {
    /// The billable tokens the token pool counts: new input, cache writes
    /// and output. Cache reads are excluded.
    #[must_use]
    pub const fn billable(&self) -> i64 {
        self.input + self.cache_write + self.output
    }

    fn of(v: &Value) -> Self {
        serde_json::from_value(v.clone()).unwrap_or_default()
    }

    fn json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        v["billable"] = json!(self.billable());
        v
    }
}

/// What the pool counts and leaves out, for every budget figure and prompt.
pub const POOL_SCOPE: &str = "The pool counts this run's stage workers only: billable tokens = new input + cache writes + output. It excludes cache reads, the coordinating chat session, earlier pipelines for the same goal and other sessions.";

/// The budget policy in `metadata.budgetMode`: `tokens` (default, a guard
/// against runaway runs on `tokenBudget`), `money` (a cost cap on
/// `costBudget`) or `none` (explicitly no limit).
#[must_use]
pub fn budget_mode(meta: &Value) -> &str {
    meta["budgetMode"].as_str().unwrap_or("tokens")
}

/// The disclosure every budget prompt carries: scope, excluded classes,
/// projection basis and what approving does.
#[must_use]
pub fn prompt_disclosure(meta: &Value, projection_basis: &str) -> String {
    let mode = match budget_mode(meta) {
        "money" => format!(
            "This pool is a cost cap of {} USD.",
            meta["costBudget"].as_f64().unwrap_or(0.0)
        ),
        _ => "This pool is a guard against runaway runs, not a cost cap.".to_owned(),
    };
    format!(
        "{POOL_SCOPE} {mode} Projection basis: the average billable tokens of {projection_basis}, times the remaining items. Approving lets the next item start without changing the pool; set the budget to \"none\" for no limit."
    )
}

/// `a + b` per class, as SQL over two jsonb expressions (constant text).
fn sum_sql(a: &str) -> String {
    let int = |k: &str| {
        format!(
            "'{k}', COALESCE(({a}->>'{k}')::bigint, 0) + COALESCE(($3::jsonb->>'{k}')::bigint, 0)"
        )
    };
    format!(
        "jsonb_build_object({}, {}, {}, {}, 'cost', COALESCE(({a}->>'cost')::float8, 0) + COALESCE(($3::jsonb->>'cost')::float8, 0))",
        int("input"),
        int("cacheWrite"),
        int("cacheRead"),
        int("output")
    )
}

/// Adds a stage's usage to `metadata.usageByItem[item]` (`_run` outside
/// items) and `metadata.usageTotals`, in one SQL update: lanes add
/// concurrently.
///
/// # Errors
/// A database error.
pub async fn add_usage(
    db: &PgPool,
    pipeline_id: &str,
    item: Option<&str>,
    u: &TokenClasses,
) -> Result<(), sqlx::Error> {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "UPDATE pipelines SET metadata = jsonb_set(jsonb_set(COALESCE(metadata, '{{}}'::jsonb), '{{usageByItem}}',
                COALESCE(metadata->'usageByItem', '{{}}'::jsonb) || jsonb_build_object($2::text, {})),
                '{{usageTotals}}', {}), updated_at = now()
              WHERE id = $1::uuid",
            sum_sql("metadata->'usageByItem'->$2::text"),
            sum_sql("metadata->'usageTotals'")
        )
    });
    sqlx::query(sqlx::AssertSqlSafe(SQL.as_str()))
        .bind(pipeline_id)
        .bind(item.unwrap_or("_run"))
        .bind(serde_json::to_string(u).unwrap_or_default())
        .execute(db)
        .await
        .map(|_| ())
}

/// A money cap that the run has reached: the summary to pause with.
#[must_use]
pub fn money_exhausted(meta: &Value) -> Option<String> {
    if budget_mode(meta) != "money" {
        return None;
    }
    let cap = meta["costBudget"].as_f64()?;
    let spent = TokenClasses::of(&meta["usageTotals"]).cost;
    (spent >= cap).then(|| {
        format!(
            "Pipeline cost cap reached ({spent:.2}/{cap:.2} USD) after finishing the current item. {POOL_SCOPE} Raise costBudget or set the budget to \"none\" to continue."
        )
    })
}

/// The run's spend report: per item and per run by class, with cost, the
/// coordinating session's spend (`cost_log` of the session minus the run's
/// own workers) and the policy.
///
/// # Errors
/// A database error.
pub async fn budget_report(db: &PgPool, pipeline_id: &str) -> Result<Value, sqlx::Error> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT metadata::text, session_id::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_optional(db)
    .await?;
    let Some((meta, session)) = row else {
        return Ok(Value::Null);
    };
    let meta: Value = serde_json::from_str(&meta).unwrap_or(Value::Null);
    let run = TokenClasses::of(&meta["usageTotals"]);
    let session_total: (i64, i64, i64, i64, f64) = match session {
        Some(s) => sqlx::query_as(
            "SELECT COALESCE(SUM(input_tokens), 0)::bigint, COALESCE(SUM(cache_creation_tokens), 0)::bigint,
                    COALESCE(SUM(cached_input_tokens), 0)::bigint, COALESCE(SUM(output_tokens), 0)::bigint,
                    COALESCE(SUM(total_cost), 0)::float8
               FROM cost_log WHERE session_id = $1::uuid
                AND created_at >= (SELECT created_at FROM pipelines WHERE id = $2::uuid)",
        )
        .bind(s)
        .bind(pipeline_id)
        .fetch_one(db)
        .await?,
        None => (0, 0, 0, 0, 0.0),
    };
    let coordinator = TokenClasses {
        input: (session_total.0 - run.input).max(0),
        cache_write: (session_total.1 - run.cache_write).max(0),
        cache_read: (session_total.2 - run.cache_read).max(0),
        output: (session_total.3 - run.output).max(0),
        cost: (session_total.4 - run.cost).max(0.0),
    };
    let by_item: serde_json::Map<String, Value> = meta["usageByItem"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), TokenClasses::of(v).json()))
        .collect();
    Ok(json!({
        "scope": POOL_SCOPE,
        "mode": budget_mode(&meta),
        "tokenBudget": meta["tokenBudget"],
        "costBudget": meta["costBudget"],
        "byItem": by_item,
        "run": run.json(),
        "coordinatorSession": coordinator.json(),
    }))
}

/// Sets the budget policy: `Some(n)` tokens, a money cap, or `None` for an
/// explicit "no limit" (never an undocumented 0).
///
/// # Errors
/// A database error.
pub async fn set_budget_policy(
    db: &PgPool,
    pipeline_id: &str,
    mode: &str,
    limit: Option<f64>,
) -> Result<bool, sqlx::Error> {
    let patch = match (mode, limit) {
        ("none", _) => json!({ "budgetMode": "none", "tokenBudget": 0 }),
        ("money", Some(cap)) if cap > 0.0 => json!({ "budgetMode": "money", "costBudget": cap }),
        #[allow(clippy::cast_possible_truncation)] // a token count
        ("tokens", Some(n)) if n > 0.0 => {
            json!({ "budgetMode": "tokens", "tokenBudget": n as i64 })
        }
        _ => return Ok(false),
    };
    Ok(sqlx::query("UPDATE pipelines SET metadata = COALESCE(metadata, '{}'::jsonb) || $2::jsonb WHERE id = $1::uuid")
        .bind(pipeline_id)
        .bind(patch.to_string())
        .execute(db)
        .await?
        .rows_affected()
        == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disclosure_names_scope_exclusions_basis_and_effect() {
        let text = prompt_disclosure(&json!({}), "2 completed items in this run");
        for part in [
            "cache reads",
            "coordinating chat session",
            "2 completed items",
            "Approving",
            "\"none\"",
            "guard",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(
            prompt_disclosure(&json!({ "budgetMode": "money", "costBudget": 5.0 }), "x")
                .contains("cost cap of 5 USD")
        );
        assert_eq!(
            TokenClasses {
                input: 1,
                cache_write: 2,
                cache_read: 100,
                output: 3,
                cost: 0.0
            }
            .billable(),
            6
        );
        assert!(
            money_exhausted(
                &json!({ "budgetMode": "money", "costBudget": 1.0, "usageTotals": { "cost": 1.0 } })
            )
            .is_some()
        );
        assert!(
            money_exhausted(
                &json!({ "budgetMode": "none", "costBudget": 1.0, "usageTotals": { "cost": 9.0 } })
            )
            .is_none()
        );
    }
}
