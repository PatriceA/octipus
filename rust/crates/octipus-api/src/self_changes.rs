//! What a turn changed about the assistant itself (memory, standing
//! instructions, persona, skills), one `self_changes` row per change, so the
//! chat can show it and the owner can take it back. A row keeps what the
//! change left behind: undo restores only while the item is still like that.
//!
//! Recording is best effort and never fails the turn that made the change.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_memory::judge::{JudgeAction, JudgeOutcome};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// The skill columns a change can touch.
const SKILL_FIELDS: [&str; 8] = [
    "name",
    "description",
    "category",
    "content",
    "principles",
    "best_practices",
    "anti_patterns",
    "frameworks",
];

/// One row, in the owner's session only: nothing is kept for a turn without a
/// session, or in somebody else's.
pub(crate) async fn record(
    db: &PgPool,
    user: &str,
    session: &str,
    kind: &str,
    target: &str,
    detail: &Value,
    summary: &str,
) {
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary: String = if summary.chars().count() > 240 {
        summary.chars().take(239).chain(['…']).collect()
    } else {
        summary
    };
    let written = sqlx::query(
        "INSERT INTO self_changes (user_id, session_id, kind, summary, target_id, detail)
         SELECT s.user_id, s.id, $3, $4, $5, $6::jsonb FROM sessions s WHERE s.id::text = $2 AND s.user_id::text = $1",
    )
    .bind(user)
    .bind(session)
    .bind(kind)
    .bind(summary)
    .bind(target)
    .bind(detail.to_string())
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::warn!(%err, kind, "A change could not be recorded");
    }
}

/// What the memory judge did with each fact.
pub(crate) async fn record_memory(
    db: &PgPool,
    user: &str,
    session: &str,
    outcomes: &[JudgeOutcome],
) {
    for o in outcomes {
        let Some(id) = o.memory_id.as_deref() else {
            continue;
        };
        let new = o.candidate.candidate.content.as_str();
        let old = o.matched_against.as_ref();
        let (kind, detail, summary) = match (o.action, old) {
            (JudgeAction::Add, _) => ("memory_added", json!({}), format!("Remembered: {new}")),
            (JudgeAction::Update, Some(old)) => (
                "memory_replaced",
                json!({ "old": old.id }),
                format!("Updated a memory: {new}"),
            ),
            (JudgeAction::Delete, Some(old)) => (
                "memory_forgotten",
                json!({}),
                format!("Forgot: {}", old.content),
            ),
            _ => continue,
        };
        record(db, user, session, kind, id, &detail, &summary).await;
    }
}

/// The persona row as it is now; `None` before it was first written.
pub(crate) async fn persona_row(db: &PgPool, user: &str) -> Option<Value> {
    sqlx::query_scalar::<_, String>(
        "SELECT to_jsonb(p)::text FROM profiles p WHERE user_id::text = $1 AND category = 'assistant' LIMIT 1",
    )
    .bind(user)
    .fetch_optional(db)
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err, "The persona could not be read");
        None
    })
    .and_then(|row| serde_json::from_str(&row).ok())
}

/// A profile as separately restorable fields: its own columns and one
/// `fact:<key>` per fact.
fn persona_fields(row: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for key in ["name", "relationship", "category"] {
        fields.insert(key.into(), row[key].clone());
    }
    for fact in row["facts"].as_array().into_iter().flatten() {
        if let Some(key) = fact["key"].as_str() {
            fields.insert(format!("fact:{key}"), fact.clone());
        }
    }
    fields
}

/// Only the fields that differ, as (before, after); `null` is absent.
fn differing(before: &Map<String, Value>, after: &Map<String, Value>) -> (Value, Value) {
    let (mut was, mut is) = (Map::new(), Map::new());
    for key in before.keys().chain(after.keys()) {
        let (b, a) = (before.get(key), after.get(key));
        if b != a {
            was.insert(key.clone(), b.cloned().unwrap_or(Value::Null));
            is.insert(key.clone(), a.cloned().unwrap_or(Value::Null));
        }
    }
    (Value::Object(was), Value::Object(is))
}

/// Compare the persona with `before` (read ahead of the write) and keep the
/// difference.
pub(crate) async fn record_persona(db: &PgPool, user: &str, session: &str, before: Option<Value>) {
    let after = persona_row(db, user).await;
    let (target, detail, summary) = match (before, after) {
        (Some(before), None) => (
            before["id"].as_str().unwrap_or_default().to_owned(),
            json!({ "deleted": before }),
            "Removed its persona".to_owned(),
        ),
        (before, Some(after)) => {
            let now = persona_fields(&after);
            // A first write also lays down the preset's defaults; only the
            // facts added count as the change.
            let was = before.as_ref().map_or_else(
                || {
                    let mut base = now.clone();
                    base.retain(|key, _| !key.starts_with("fact:extra:"));
                    base
                },
                persona_fields,
            );
            let (was, is) = differing(&was, &now);
            let changed = is.as_object().cloned().unwrap_or_default();
            if changed.is_empty() {
                return;
            }
            let added: Vec<&str> = changed
                .iter()
                .filter(|(key, _)| key.starts_with("fact:extra:") && was[key.as_str()].is_null())
                .filter_map(|(_, fact)| fact["value"].as_str())
                .collect();
            let summary = if added.len() == changed.len() {
                format!("Added to its persona: {}", added.join("; "))
            } else {
                "Changed its persona".to_owned()
            };
            (
                after["id"].as_str().unwrap_or_default().to_owned(),
                json!({ "before": was, "after": is }),
                summary,
            )
        }
        (None, None) => return,
    };
    record(db, user, session, "persona", &target, &detail, &summary).await;
}

/// The restorable columns of a skill.
pub(crate) async fn skill_row(db: &PgPool, id: &str) -> Option<Map<String, Value>> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT to_jsonb(s)::text FROM skills s WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "The skill could not be read");
                None
            });
    let row: Value = serde_json::from_str(&row?).ok()?;
    Some(
        SKILL_FIELDS
            .iter()
            .map(|f| ((*f).to_owned(), row[*f].clone()))
            .collect(),
    )
}

/// Compare the skill with `before` and keep the difference.
pub(crate) async fn record_skill(
    db: &PgPool,
    user: &str,
    session: &str,
    id: &str,
    before: Option<Map<String, Value>>,
) {
    let (Some(before), Some(after)) = (before, skill_row(db, id).await) else {
        return;
    };
    let (was, is) = differing(&before, &after);
    if is.as_object().is_none_or(Map::is_empty) {
        return;
    }
    let name = after["name"].as_str().unwrap_or(id);
    record(
        db,
        user,
        session,
        "skill",
        id,
        &json!({ "before": was, "after": is }),
        &format!("Updated the skill: {name}"),
    )
    .await;
}

fn internal(err: &dyn std::fmt::Display) -> Failure {
    Failure::Internal(err.to_string())
}

fn refusal(code: StatusCode, message: &str) -> Reply {
    Reply::status(code, json!({ "error": message }))
}

/// `GET /api/sessions/{id}/self-changes`: the newest 100, oldest first.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(refusal(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let db = state.db().map_err(|e| internal(&e))?;
    let rows: String = sqlx::query_scalar(
        "SELECT coalesce(json_agg(json_build_object('id', c.id, 'kind', c.kind, 'summary', c.summary,
                'createdAt', c.created_at, 'undone', c.undone_at IS NOT NULL) ORDER BY c.created_at), '[]'::json)::text
           FROM (SELECT * FROM self_changes WHERE session_id::text = $1 AND user_id::text = $2
                  ORDER BY created_at DESC LIMIT 100) c",
    )
    .bind(&id)
    .bind(&user.id)
    .fetch_one(db)
    .await
    .map_err(|e| internal(&e))?;
    let changes: Value = serde_json::from_str(&rows).map_err(|e| internal(&e))?;
    Ok(Reply::ok(json!({ "changes": changes })))
}

/// `POST /api/sessions/{id}/self-changes/{changeId}/undo`: 409 when the item
/// has changed again since, and nothing is written.
pub(crate) async fn undo(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, change)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(refusal(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let db = state.db().map_err(|e| internal(&e))?;
    let mut tx = db.begin().await.map_err(|e| internal(&e))?;
    let found: Option<(String, String, String)> = sqlx::query_as(
        "SELECT kind, target_id, detail::text FROM self_changes
          WHERE id::text = $1 AND session_id::text = $2 AND user_id::text = $3 AND undone_at IS NULL FOR UPDATE",
    )
    .bind(&change)
    .bind(&id)
    .bind(&user.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| internal(&e))?;
    let Some((kind, target, detail)) = found else {
        return Ok(refusal(StatusCode::NOT_FOUND, "Nothing left to undo"));
    };
    let detail: Value = serde_json::from_str(&detail).map_err(|e| internal(&e))?;
    let admin = p.is_admin();
    if !revert(&mut tx, &user.id, admin, &kind, &target, &detail)
        .await
        .map_err(|e| internal(&e))?
    {
        // Dropping the transaction rolls back whatever half was done.
        return Ok(refusal(
            StatusCode::CONFLICT,
            "It has changed since, so it was left as it is",
        ));
    }
    sqlx::query("UPDATE self_changes SET undone_at = now() WHERE id::text = $1")
        .bind(&change)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal(&e))?;
    tx.commit().await.map_err(|e| internal(&e))?;
    Ok(Reply::ok(json!({ "undone": true })))
}

/// Exactly one row, or the item is not as the change left it.
async fn one(
    tx: &mut Transaction<'_, Postgres>,
    sql: &str,
    binds: &[&str],
) -> Result<bool, sqlx::Error> {
    let mut query = sqlx::query(AssertSqlSafe(sql.to_owned()));
    for value in binds {
        query = query.bind(*value);
    }
    Ok(query.execute(&mut **tx).await?.rows_affected() == 1)
}

const LIVE: &str = "superseded_by IS NULL AND (valid_until IS NULL OR valid_until > now()) \
                    AND (expires_at IS NULL OR expires_at > now())";

async fn revert(
    tx: &mut Transaction<'_, Postgres>,
    user: &str,
    admin: bool,
    kind: &str,
    target: &str,
    detail: &Value,
) -> Result<bool, sqlx::Error> {
    let retire_memory = format!(
        "UPDATE memories SET valid_until = now(), updated_at = now() WHERE id::text = $1 AND user_id::text = $2 AND {LIVE}"
    );
    match kind {
        "memory_added" => one(tx, &retire_memory, &[target, user]).await,
        "memory_replaced" => {
            let old = detail["old"].as_str().unwrap_or_default();
            Ok(one(tx, &retire_memory, &[target, user]).await?
                && one(
                    tx,
                    "UPDATE memories SET superseded_by = NULL, archive_reason = NULL, updated_at = now()
                      WHERE id::text = $1 AND superseded_by::text = $2 AND user_id::text = $3",
                    &[old, target, user],
                )
                .await?)
        }
        "memory_forgotten" => {
            one(
                tx,
                "UPDATE memories SET valid_until = NULL, archive_reason = NULL, updated_at = now()
                  WHERE id::text = $1 AND user_id::text = $2 AND superseded_by IS NULL
                    AND valid_until IS NOT NULL AND archive_reason = 'contradicted'",
                &[target, user],
            )
            .await
        }
        "instruction_saved" => {
            let retired = one(
                tx,
                "UPDATE companion_instructions SET state = 'retired', retired_reason = 'undone', retired_at = now()
                  WHERE id::text = $1 AND user_id::text = $2 AND state = 'active'",
                &[target, user],
            )
            .await?;
            match detail["replaced"].as_str() {
                Some(replaced) if retired => {
                    one(
                        tx,
                        "UPDATE companion_instructions SET state = 'active', retired_reason = NULL, retired_at = NULL
                          WHERE id::text = $1 AND user_id::text = $2 AND state = 'retired' AND retired_reason = 'replaced'",
                        &[replaced, user],
                    )
                    .await
                }
                _ => Ok(retired),
            }
        }
        "instruction_retired" => {
            one(
                tx,
                "UPDATE companion_instructions SET state = 'active', retired_reason = NULL, retired_at = NULL
                  WHERE id::text = $1 AND user_id::text = $2 AND state = 'retired' AND retired_reason = 'removed'",
                &[target, user],
            )
            .await
        }
        "persona" => revert_persona(tx, user, target, detail).await,
        "skill" => revert_skill(tx, user, admin, target, detail).await,
        _ => Ok(false),
    }
}

async fn revert_persona(
    tx: &mut Transaction<'_, Postgres>,
    user: &str,
    target: &str,
    detail: &Value,
) -> Result<bool, sqlx::Error> {
    if let Some(deleted) = detail.get("deleted") {
        return one(
            tx,
            "INSERT INTO profiles SELECT * FROM jsonb_populate_record(NULL::profiles, $1::jsonb)
              WHERE NOT EXISTS (SELECT 1 FROM profiles WHERE user_id::text = $2 AND category = 'assistant')",
            &[&deleted.to_string(), user],
        )
        .await;
    }
    let row: Option<String> = sqlx::query_scalar(
        "SELECT to_jsonb(p)::text FROM profiles p WHERE id::text = $1 AND user_id::text = $2 FOR UPDATE",
    )
    .bind(target)
    .bind(user)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row.and_then(|r| serde_json::from_str::<Value>(&r).ok()) else {
        return Ok(false);
    };
    let Some(restored) = restored_persona(&row, detail) else {
        return Ok(false);
    };
    one(
        tx,
        "UPDATE profiles p SET name = n.name, relationship = n.relationship, category = n.category,
                facts = n.facts, updated_at = now()
           FROM jsonb_populate_record(NULL::profiles, $1::jsonb) n WHERE p.id::text = $2",
        &[&restored.to_string(), target],
    )
    .await
}

/// `row` with the change taken back, or `None` when a field it touched has
/// moved on. Other fields, and the order of the facts, stay as they are.
fn restored_persona(row: &Value, detail: &Value) -> Option<Value> {
    let current = persona_fields(row);
    let (before, after) = (detail["before"].as_object()?, detail["after"].as_object()?);
    if after
        .iter()
        .any(|(key, value)| current.get(key).unwrap_or(&Value::Null) != value)
    {
        return None;
    }
    let mut row = row.clone();
    let mut facts = row["facts"].as_array().cloned().unwrap_or_default();
    for (key, value) in before {
        let Some(fact_key) = key.strip_prefix("fact:") else {
            row[key.as_str()] = value.clone();
            continue;
        };
        let at = facts.iter().position(|f| f["key"] == fact_key);
        match (at, value.is_null()) {
            (Some(at), true) => {
                facts.remove(at);
            }
            (Some(at), false) => facts[at] = value.clone(),
            (None, false) => facts.push(value.clone()),
            (None, true) => {}
        }
    }
    row["facts"] = Value::Array(facts);
    Some(row)
}

async fn revert_skill(
    tx: &mut Transaction<'_, Postgres>,
    user: &str,
    admin: bool,
    target: &str,
    detail: &Value,
) -> Result<bool, sqlx::Error> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1 AND ($3 OR (user_id::text = $2 AND NOT is_system)) FOR UPDATE",
    )
    .bind(target)
    .bind(user)
    .bind(admin)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row.and_then(|r| serde_json::from_str::<Value>(&r).ok()) else {
        return Ok(false);
    };
    let (Some(before), Some(after)) = (detail["before"].as_object(), detail["after"].as_object())
    else {
        return Ok(false);
    };
    if after.iter().any(|(key, value)| &row[key.as_str()] != value) {
        return Ok(false);
    }
    // A name or description put back needs a new embedding.
    let reembed = before.contains_key("name") || before.contains_key("description");
    let mut restored = row.clone();
    for (key, value) in before {
        restored[key.as_str()] = value.clone();
    }
    one(
        tx,
        &format!(
            "UPDATE skills s SET name = n.name, description = n.description, category = n.category, content = n.content,
                    principles = n.principles, best_practices = n.best_practices, anti_patterns = n.anti_patterns,
                    frameworks = n.frameworks, updated_at = now(){}
               FROM jsonb_populate_record(NULL::skills, $1::jsonb - 'description_embedding') n WHERE s.id = $2",
            if reembed {
                ", description_embedding = NULL, description_hash = NULL"
            } else {
                ""
            }
        ),
        &[&restored.to_string(), target],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_persona_fact_is_taken_back_and_the_rest_stays() {
        let fact = |key: &str, value: &str| json!({ "key": key, "value": value });
        let row = json!({ "name": "Octi", "relationship": "self", "category": "assistant",
            "facts": [fact("tone", "dry"), fact("extra:0", "a"), fact("extra:1", "b")] });
        let detail = json!({ "before": { "fact:extra:0": null }, "after": { "fact:extra:0": fact("extra:0", "a") } });
        let restored = restored_persona(&row, &detail).unwrap();
        assert_eq!(
            restored["facts"],
            json!([fact("tone", "dry"), fact("extra:1", "b")])
        );
        // Changed again since: left alone.
        let detail = json!({ "before": { "fact:tone": null }, "after": { "fact:tone": fact("tone", "warm") } });
        assert_eq!(restored_persona(&row, &detail), None);
    }

    #[test]
    fn only_what_differs_is_kept() {
        let map = |v: Value| v.as_object().cloned().unwrap();
        let (was, is) = differing(
            &map(json!({ "name": "a", "content": "x", "gone": 1 })),
            &map(json!({ "name": "a", "content": "y" })),
        );
        assert_eq!(was, json!({ "content": "x", "gone": 1 }));
        assert_eq!(is, json!({ "content": "y", "gone": null }));
    }
}
