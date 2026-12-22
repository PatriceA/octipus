//! Model-free memory repair (src/core/memory/repair.ts), run daily by the
//! cron loop. Two passes, no model and no embedding call:
//!
//! 1. Expire: a row still active whose `expires_at` has passed is retired
//!    (`valid_until = expires_at`, `archive_reason = 'expired'`).
//! 2. Merge: live rows of one user and scope with the same fact type, kind
//!    and end whose [`fact_key`] is equal fold into one: the most-read, then
//!    the oldest, is kept; the others point at it (`archive_reason =
//!    'merged'`). A kept tentative row becomes observed when a duplicate came
//!    from another message, and takes a duplicate's quote if it had none.
//!
//! Every write is guarded on the row still being active, so two instances
//! may run it at once.

use std::collections::HashMap;

use serde::Serialize;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use crate::Error;
use crate::quote_basis::fact_key;

/// `MemoryRepairResult`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MemoryRepairResult {
    pub expired: u64,
    pub merged: u64,
}

/// `RepairRow`. Times are epoch ms (`expires_at` also as `toISOString()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairRow {
    pub id: String,
    pub workspace_id: Option<String>,
    pub agent_scope: Option<String>,
    pub fact_type: String,
    pub kind: Option<String>,
    pub expires_at: Option<String>,
    pub content: String,
    pub source_message_id: Option<String>,
    pub source_quote: Option<String>,
    pub status: Option<String>,
    pub access_count: i32,
    pub created_at_ms: i64,
}

impl<'r> sqlx::FromRow<'r, PgRow> for RepairRow {
    fn from_row(r: &'r PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            workspace_id: r.try_get("workspace_id")?,
            agent_scope: r.try_get("agent_scope")?,
            fact_type: r.try_get("fact_type")?,
            kind: r.try_get("kind")?,
            expires_at: r.try_get("expires_at")?,
            content: r.try_get("content")?,
            source_message_id: r.try_get("source_message_id")?,
            source_quote: r.try_get("source_quote")?,
            status: r.try_get("status")?,
            access_count: r.try_get("access_count")?,
            created_at_ms: r.try_get("created_at_ms")?,
        })
    }
}

/// A group of exact duplicates: the row kept and the rows folded into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePlan {
    pub keep: RepairRow,
    pub merge: Vec<RepairRow>,
}

/// `planMerges`: groups in first-seen order. Pure.
#[must_use]
pub fn plan_merges(rows: &[RepairRow]) -> Vec<MergePlan> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<RepairRow>> = HashMap::new();
    for row in rows {
        let key = [
            row.workspace_id.as_deref().unwrap_or_default(),
            row.agent_scope.as_deref().unwrap_or_default(),
            &row.fact_type,
            row.kind.as_deref().unwrap_or_default(),
            row.expires_at.as_deref().unwrap_or("permanent"),
            &fact_key(&row.content),
        ]
        .join("\0");
        let group = groups.entry(key.clone()).or_default();
        if group.is_empty() {
            order.push(key);
        }
        group.push(row.clone());
    }
    order
        .into_iter()
        .filter_map(|key| {
            let mut group = groups.remove(&key)?;
            if group.len() < 2 {
                return None;
            }
            // ponytail: `localeCompare` on ids is plain order for same-shape uuids.
            group.sort_by(|a, b| {
                b.access_count
                    .cmp(&a.access_count)
                    .then(a.created_at_ms.cmp(&b.created_at_ms))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let keep = group.remove(0);
            Some(MergePlan { keep, merge: group })
        })
        .collect()
}

/// `$n` epoch ms as a `timestamptz`, exactly.
const AT: &str = "(timestamptz 'epoch' + $1::bigint * interval '1 millisecond')";

async fn expire_past_due(db: &PgPool, now_ms: i64) -> Result<u64, Error> {
    let sql = format!(
        "UPDATE memories SET valid_until = expires_at, archive_reason = 'expired', updated_at = {AT}
          WHERE expires_at IS NOT NULL AND expires_at <= {AT}
            AND superseded_by IS NULL AND valid_until IS NULL"
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now_ms)
        .execute(db)
        .await?
        .rows_affected())
}

async fn merge_duplicates(db: &PgPool, user_id: &str, now_ms: i64) -> Result<u64, Error> {
    let sql = format!(
        "SELECT id::text AS id, workspace_id::text AS workspace_id, agent_scope, fact_type, kind,
                to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS expires_at,
                content, source_message_id::text AS source_message_id, source_quote, status, access_count,
                floor(extract(epoch FROM created_at) * 1000)::bigint AS created_at_ms
           FROM memories
          WHERE user_id = $2::uuid AND superseded_by IS NULL
            AND (valid_until IS NULL OR valid_until > {AT})
            AND (expires_at IS NULL OR expires_at > {AT})
          ORDER BY created_at ASC"
    );
    let rows: Vec<RepairRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now_ms)
        .bind(user_id)
        .fetch_all(db)
        .await?;
    let mut merged = 0;
    for MergePlan { keep, merge } in plan_merges(&rows) {
        let other_source = merge.iter().any(|m| {
            m.source_message_id
                .as_deref()
                .is_some_and(|s| !s.is_empty() && Some(s) != keep.source_message_id.as_deref())
        });
        let quoted = if keep.source_quote.as_deref().is_some_and(|q| !q.is_empty()) {
            None
        } else {
            merge
                .iter()
                .find(|m| m.source_quote.as_deref().is_some_and(|q| !q.is_empty()))
        };
        let ids: Vec<String> = merge.iter().map(|m| m.id.clone()).collect();
        let mut tx = db.begin().await?;
        let fold = format!(
            "UPDATE memories SET superseded_by = $2::uuid, archive_reason = 'merged', updated_at = {AT}
              WHERE id = ANY($3::uuid[]) AND superseded_by IS NULL"
        );
        let done = sqlx::query(sqlx::AssertSqlSafe(fold))
            .bind(now_ms)
            .bind(&keep.id)
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        merged += done;
        let observe = other_source && keep.status.as_deref() == Some("tentative");
        if done > 0 && (observe || quoted.is_some()) {
            let patch = format!(
                "UPDATE memories SET updated_at = {AT},
                        status = CASE WHEN $3 THEN 'observed' ELSE status END,
                        source_quote = CASE WHEN $4 THEN $5 ELSE source_quote END,
                        source_message_id = CASE WHEN $4 THEN $6::uuid ELSE source_message_id END
                  WHERE id = $2::uuid"
            );
            sqlx::query(sqlx::AssertSqlSafe(patch))
                .bind(now_ms)
                .bind(&keep.id)
                .bind(observe)
                .bind(quoted.is_some())
                .bind(quoted.and_then(|q| q.source_quote.clone()))
                .bind(quoted.and_then(|q| q.source_message_id.clone()))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    Ok(merged)
}

/// `repairMemories(now)`: both passes over every user.
///
/// # Errors
/// A failed statement; passes already committed stay.
pub async fn repair_memories(db: &PgPool, now_ms: i64) -> Result<MemoryRepairResult, Error> {
    let expired = expire_past_due(db, now_ms).await?;
    let users: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT user_id::text FROM memories WHERE superseded_by IS NULL",
    )
    .fetch_all(db)
    .await?;
    let mut merged = 0;
    for user in users {
        merged += merge_duplicates(db, &user, now_ms).await?;
    }
    Ok(MemoryRepairResult { expired, merged })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, content: &str, access: i32, created: i64) -> RepairRow {
        RepairRow {
            id: id.into(),
            workspace_id: None,
            agent_scope: None,
            fact_type: "preference".into(),
            kind: None,
            expires_at: None,
            content: content.into(),
            source_message_id: None,
            source_quote: None,
            status: None,
            access_count: access,
            created_at_ms: created,
        }
    }

    #[test]
    fn keeps_most_read_then_oldest_then_lowest_id() {
        let mut ending = row("e", "Likes tabs.", 9, 0);
        ending.expires_at = Some("2026-12-01T00:00:00.000Z".into());
        let rows = [
            row("c", "Likes tabs", 1, 5),
            row("b", "likes TABS!", 3, 9),
            row("a", "Likes tabs.", 3, 9),
            row("d", "Likes spaces", 7, 1),
            ending,
        ];
        let plans = plan_merges(&rows);
        assert_eq!(
            plans.len(),
            1,
            "an ending fact never folds into a permanent one"
        );
        assert_eq!(plans[0].keep.id, "a");
        let merged: Vec<&str> = plans[0].merge.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(merged, ["b", "c"]);
    }
}
