//! `octipus check-embedding-drift` and `octipus backfill-topic-roles`
//! (`scripts/check-embedding-drift.ts`, `scripts/backfill-topic-roles.ts`).
//! Both print what the Node scripts print, line for line.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};
use sqlx::PgPool;

/// The drift report and whether any table holds more than one
/// `embedding_version` (the script's exit code 1).
///
/// # Errors
/// A database error.
pub async fn check_embedding_drift(db: &PgPool) -> Result<(String, bool), sqlx::Error> {
    let mut out = String::new();
    let mut drifted = false;
    for table in ["embeddings", "memories"] {
        let versions: Vec<(String, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT embedding_version, count(*)::int AS count FROM {table} WHERE embedding IS NOT NULL \
             GROUP BY embedding_version ORDER BY count DESC"
        )))
        .fetch_all(db)
        .await?;
        match versions.as_slice() {
            [] => {
                let _ = writeln!(out, "[{table}] empty — nothing to check.");
            }
            [(v, n)] => {
                let _ = writeln!(out, "[{table}] OK — single version: {v} ({n} rows).");
            }
            many => {
                drifted = true;
                let _ = writeln!(
                    out,
                    "[{table}] DRIFT — {} distinct embedding_version values:",
                    many.len()
                );
                for (v, n) in many {
                    let _ = writeln!(out, "  - {v}  {n} rows");
                }
                let _ = writeln!(
                    out,
                    "[{table}] Remediation: pick the canonical version, delete the rest, and re-index the affected source rows. Different vector spaces don't cross-compare."
                );
            }
        }
    }
    Ok((out, drifted))
}

/// `localeCompare` for the model names and topics this script sorts.
// ponytail: ICU root collation approximated (case-insensitive, then
// lowercase first); exact for ASCII letters/digits, not for punctuation-only
// differences. Pull in an ICU collator if such names ever tie on priority.
fn locale_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

fn canon(o: &Map<String, Value>) -> String {
    let mut entries: Vec<_> = o.iter().collect();
    entries.sort_by(|x, y| locale_cmp(x.0, y.0));
    let sorted: Map<String, Value> = entries
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Value::Object(sorted).to_string()
}

/// `scripts/backfill-topic-roles.ts`: the highest-priority model of each
/// topic (name breaks ties) becomes its `primary`; every model's
/// `topic_roles` is rewritten when it differs. Returns the printed report.
///
/// # Errors
/// A database error or a `topic_roles` value that is not a JSON object.
pub async fn backfill_topic_roles(db: &PgPool) -> anyhow::Result<String> {
    let models: Vec<(String, i32, Option<Vec<String>>, Option<String>)> =
        sqlx::query_as("SELECT name, priority, topics, topic_roles::text FROM model_config")
            .fetch_all(db)
            .await?;
    let mut sorted: Vec<_> = models.iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| locale_cmp(&a.0, &b.0)));
    let mut winner: HashMap<&str, &str> = HashMap::new();
    for m in &sorted {
        for topic in m.2.iter().flatten() {
            winner.entry(topic).or_insert(&m.0);
        }
    }
    let (mut updated, mut unchanged) = (0, 0);
    let mut out = String::new();
    for (name, _, topics, roles) in &models {
        let mut next = Map::new();
        for topic in topics.iter().flatten() {
            if winner.get(topic.as_str()) == Some(&name.as_str()) {
                next.insert(topic.clone(), Value::from("primary"));
            }
        }
        let current: Map<String, Value> = match roles.as_deref() {
            None | Some("null") => Map::new(),
            Some(text) => serde_json::from_str(text)?,
        };
        if canon(&current) == canon(&next) {
            unchanged += 1;
            continue;
        }
        sqlx::query(
            "UPDATE model_config SET topic_roles = $2::jsonb, updated_at = now() WHERE name = $1",
        )
        .bind(name)
        .bind(Value::Object(next.clone()).to_string())
        .execute(db)
        .await?;
        updated += 1;
        let _ = writeln!(
            out,
            "  {name}: {} → {}",
            Value::Object(current),
            Value::Object(next)
        );
    }
    let _ = writeln!(
        out,
        "\nBackfill complete: {updated} updated, {unchanged} unchanged."
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_order_is_case_insensitive_lowercase_first() {
        let mut v = vec!["b", "A", "a", "B"];
        v.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(v, ["a", "A", "b", "B"]);
    }
}
