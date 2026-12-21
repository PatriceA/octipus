//! `swarm_nodes` and the swarm half of `run_events`
//! (`src/core/swarm/node-repository.ts`, `ledger-repository.ts`): the
//! [`SwarmStore`] seam the spawner, ledger and orphan reaper write through,
//! and its Postgres implementation [`PgSwarmStore`].

use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::policy::SpawnCache;
use super::{ChildKind, ChildResult, ChildStatus, ScorerOutcome, SpawnMode, SwarmReceipt};

/// `TASK_BRIEF_PREVIEW_MAX` (UTF-16 code units).
pub const TASK_BRIEF_PREVIEW_MAX: usize = 4_000;

/// A store failure, as text (Node logs or rethrows the driver's message).
pub type StoreError = String;

/// `(id, parent_node_id)` of a reaped detached child.
pub type Reaped = Vec<(String, Option<String>)>;

type EventRow = (i64, String, Option<String>, String, Option<String>, i64);

/// The insert of a running child node (`swarmNodeRepository.create`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNode {
    pub id: String,
    /// A UUID.
    pub root_session_id: String,
    pub user_id: Option<String>,
    /// A UUID; `None` = user level.
    pub workspace_id: Option<String>,
    pub parent_node_id: Option<String>,
    pub depth: u8,
    pub kind: ChildKind,
    pub role: String,
    pub expert_id: Option<String>,
    pub topic_path: String,
    pub subtopic: Option<String>,
    pub model: String,
    pub token_cap: u64,
    pub wall_clock_cap_ms: u64,
    pub fan_out_cap: u32,
    pub brief_hash: String,
    pub task_brief_preview: String,
    pub spawn_mode: SpawnMode,
    pub planned: bool,
}

/// A terminal update (`updateStatus`).
#[derive(Debug, Clone, PartialEq)]
pub struct NodeUpdate {
    /// `swarm_node_status`.
    pub status: &'static str,
    pub tokens_used: u64,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// The columns of a node row the lifecycle reads back.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub id: String,
    pub root_session_id: String,
    pub parent_node_id: Option<String>,
    pub workspace_id: Option<String>,
    pub status: String,
    pub spawn_mode: String,
    pub tokens_used: i64,
    pub error: Option<String>,
    pub result: Option<Value>,
    pub collected: bool,
    pub completed: bool,
    pub cache_hits: i32,
}

/// `SwarmLedgerEventType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerEvent {
    Spawn,
    Result,
    Cancel,
    Reconcile,
}

impl LedgerEvent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Result => "result",
            Self::Cancel => "cancel",
            Self::Reconcile => "reconcile",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "spawn" => Self::Spawn,
            "result" => Self::Result,
            "cancel" => Self::Cancel,
            "reconcile" => Self::Reconcile,
            _ => return None,
        })
    }
}

/// One swarm-node event as read back (`SwarmLedgerRow`).
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub seq: i64,
    pub node_id: String,
    pub parent_node_id: Option<String>,
    pub event: LedgerEvent,
    pub payload: Option<Value>,
    pub created_at_ms: i64,
}

/// The persistence the swarm lifecycle needs. Object-safe so the spawn
/// policy can carry `&dyn SwarmStore`; tests implement it in memory.
pub trait SwarmStore: Send + Sync {
    fn create_node<'a>(&'a self, node: &'a NewNode) -> BoxFuture<'a, Result<(), StoreError>>;
    fn update_status<'a>(
        &'a self,
        id: &'a str,
        update: &'a NodeUpdate,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Flip to `cancelled` only a `running` row; `true` when one flipped.
    fn cancel_if_running<'a>(
        &'a self,
        id: &'a str,
        error: &'a str,
    ) -> BoxFuture<'a, Result<bool, StoreError>>;
    fn cancel_nodes<'a>(
        &'a self,
        ids: &'a [String],
        error: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    fn mark_collected<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Ids of `running` rows created before `now − older_than`.
    fn find_running_older_than(
        &self,
        older_than: Duration,
    ) -> BoxFuture<'_, Result<Vec<String>, StoreError>>;
    /// Cancel running detached children whose parent is terminal; returns
    /// `(id, parent)` of each.
    fn reap_uncollected_detached(&self) -> BoxFuture<'_, Result<Reaped, StoreError>>;
    fn append_event<'a>(
        &'a self,
        root_session_id: &'a str,
        node_id: &'a str,
        parent_node_id: Option<&'a str>,
        event: LedgerEvent,
        payload: Option<Value>,
    ) -> BoxFuture<'a, Result<i64, StoreError>>;
    fn events_by_root<'a>(
        &'a self,
        root_session_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LedgerRow>, StoreError>>;
    fn roots_with_incomplete(&self) -> BoxFuture<'_, Result<Vec<String>, StoreError>>;
}

/// The persisted `result` jsonb (`SwarmChildResult`).
#[must_use]
pub fn child_result_json(r: &ChildResult) -> Value {
    let mut v = json!({
        "nodeId": r.node_id,
        "kind": r.kind.as_str(),
        "status": r.status.as_str(),
        "output": r.output,
        "usedTokens": r.used_tokens,
        "durationMs": r.duration_ms,
        "spawnedChildren": [],
    });
    if let Some(n) = &r.notes {
        v["notes"] = json!(n);
    }
    if let Some(rec) = &r.receipt {
        v["receipt"] = rec.to_json();
    }
    if let Some(w) = &r.worktree {
        v["worktree"] = serde_json::to_value(w).unwrap_or(Value::Null);
    }
    if let Some(o) = &r.scorer_outcome {
        v["scorerOutcome"] = serde_json::to_value(o).unwrap_or(Value::Null);
    }
    v
}

fn status_from(s: &str) -> Option<ChildStatus> {
    use ChildStatus as S;
    Some(match s {
        "ok" => S::Ok,
        "budget" => S::Budget,
        "timeout" => S::Timeout,
        "tool_error" => S::ToolError,
        "provider_error" => S::ProviderError,
        "cancelled" => S::Cancelled,
        "denied" => S::Denied,
        "concurrency_limit" => S::ConcurrencyLimit,
        "cache_hit" => S::CacheHit,
        "contract_failed" => S::ContractFailed,
        _ => return None,
    })
}

fn kind_from(s: &str) -> ChildKind {
    if s == "agent" {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    }
}

/// [`SwarmReceipt::to_json`] read back.
fn receipt_from_json(v: &Value) -> Option<SwarmReceipt> {
    Some(SwarmReceipt {
        node_id: v.get("nodeId")?.as_str()?.to_owned(),
        kind: kind_from(v.get("kind")?.as_str()?),
        status: status_from(v.get("status")?.as_str()?)?,
        side_effects: serde_json::from_value(v.get("sideEffects")?.clone()).ok()?,
        tokens_used: v.get("tokens")?.get("used")?.as_u64()?,
        tokens_cap: v.get("tokens")?.get("cap")?.as_u64()?,
        duration_ms: v.get("durationMs")?.as_u64()?,
        unavailable: serde_json::from_value(v.get("unavailable")?.clone()).ok()?,
        worktree: v
            .get("worktree")
            .and_then(|w| serde_json::from_value(w.clone()).ok()),
    })
}

/// A stored `result` back into a [`ChildResult`]; `None` when it is not one.
#[must_use]
pub fn child_result_from_json(v: &Value) -> Option<ChildResult> {
    let kind = kind_from(v.get("kind")?.as_str()?);
    let output = match v.get("output") {
        Some(Value::String(s)) => Some(s.clone()),
        None | Some(Value::Null) => None,
        Some(other) => Some(other.to_string()),
    };
    let mut r = ChildResult::new(
        v.get("nodeId")?.as_str()?.to_owned(),
        kind,
        status_from(v.get("status")?.as_str()?)?,
        output,
        v.get("usedTokens").and_then(Value::as_u64).unwrap_or(0),
        v.get("notes").and_then(Value::as_str).map(str::to_owned),
    );
    r.duration_ms = v.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
    r.receipt = v.get("receipt").and_then(receipt_from_json);
    r.worktree = v
        .get("worktree")
        .and_then(|w| serde_json::from_value(w.clone()).ok());
    r.scorer_outcome = v
        .get("scorerOutcome")
        .and_then(|x| serde_json::from_value::<ScorerOutcome>(x.clone()).ok());
    Some(r)
}

/// `brief.taskBrief.slice(0, TASK_BRIEF_PREVIEW_MAX)`; never splits a char
/// (JavaScript may keep half a surrogate pair).
#[must_use]
pub fn brief_preview(brief: &str) -> String {
    let mut units = 0;
    brief
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= TASK_BRIEF_PREVIEW_MAX
        })
        .collect()
}

/// [`SwarmStore`] on the shared Postgres pool.
#[derive(Debug, Clone)]
pub struct PgSwarmStore {
    pool: PgPool,
}

impl PgSwarmStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// `findById`.
    ///
    /// # Errors
    /// The query failed.
    pub async fn find_node(&self, id: &str) -> Result<Option<NodeRow>, StoreError> {
        type Row = (
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
            i32,
            Option<String>,
            Option<String>,
            bool,
            bool,
            i32,
        );
        let row: Option<Row> = sqlx::query_as(
            "SELECT id, root_session_id::text, parent_node_id, workspace_id::text, status::text,
                    spawn_mode, tokens_used, error, result::text, collected_at IS NOT NULL,
                    completed_at IS NOT NULL, cache_hits
             FROM swarm_nodes WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|r| NodeRow {
            id: r.0,
            root_session_id: r.1,
            parent_node_id: r.2,
            workspace_id: r.3,
            status: r.4,
            spawn_mode: r.5,
            tokens_used: i64::from(r.6),
            error: r.7,
            result: r.8.and_then(|t| serde_json::from_str(&t).ok()),
            collected: r.9,
            completed: r.10,
            cache_hits: r.11,
        }))
    }
}

fn err(e: &sqlx::Error) -> StoreError {
    e.to_string()
}

fn int(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

impl SwarmStore for PgSwarmStore {
    fn create_node<'a>(&'a self, n: &'a NewNode) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO swarm_nodes (id, root_session_id, user_id, workspace_id, parent_node_id,
                     depth, kind, role, expert_id, topic_path, subtopic, model, status, token_cap,
                     wall_clock_cap_ms, fan_out_cap, brief_hash, task_brief_preview, spawn_mode, planned)
                 VALUES ($1, $2::uuid, $3, $4::uuid, $5, $6, $7::swarm_node_kind, $8, $9::uuid, $10,
                     $11, $12, 'running', $13::int, $14::int, $15, $16, $17, $18, $19)",
            )
            .bind(&n.id)
            .bind(&n.root_session_id)
            .bind(&n.user_id)
            .bind(&n.workspace_id)
            .bind(&n.parent_node_id)
            .bind(i32::from(n.depth))
            .bind(n.kind.as_str())
            .bind(&n.role)
            .bind(&n.expert_id)
            .bind(&n.topic_path)
            .bind(&n.subtopic)
            .bind(&n.model)
            .bind(int(n.token_cap))
            .bind(int(n.wall_clock_cap_ms))
            .bind(i64::from(n.fan_out_cap))
            .bind(&n.brief_hash)
            .bind(&n.task_brief_preview)
            .bind(n.spawn_mode.as_str())
            .bind(n.planned)
            .execute(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn update_status<'a>(
        &'a self,
        id: &'a str,
        u: &'a NodeUpdate,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            // Drizzle skips `undefined` fields: a missing result/error keeps
            // the stored one.
            sqlx::query(
                "UPDATE swarm_nodes SET status = $2::swarm_node_status, tokens_used = $3::int,
                     result = COALESCE($4::jsonb, result), error = COALESCE($5, error), completed_at = now()
                 WHERE id = $1",
            )
            .bind(id)
            .bind(u.status)
            .bind(int(u.tokens_used))
            .bind(u.result.as_ref().map(Value::to_string))
            .bind(&u.error)
            .execute(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn cancel_if_running<'a>(
        &'a self,
        id: &'a str,
        error: &'a str,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let r = sqlx::query(
                "UPDATE swarm_nodes SET status = 'cancelled', error = $2, completed_at = now()
                 WHERE id = $1 AND status = 'running'",
            )
            .bind(id)
            .bind(error)
            .execute(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            Ok(r.rows_affected() > 0)
        })
    }

    fn cancel_nodes<'a>(
        &'a self,
        ids: &'a [String],
        error: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(());
            }
            sqlx::query(
                "UPDATE swarm_nodes SET status = 'cancelled', error = $2, completed_at = now()
                 WHERE id = ANY($1)",
            )
            .bind(ids)
            .bind(error)
            .execute(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn mark_collected<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query("UPDATE swarm_nodes SET collected_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn find_running_older_than(
        &self,
        older_than: Duration,
    ) -> BoxFuture<'_, Result<Vec<String>, StoreError>> {
        Box::pin(async move {
            // ponytail: the database clock on both sides of the comparison;
            // Node compares the app clock to `created_at` (skew-prone).
            sqlx::query_scalar(
                "SELECT id FROM swarm_nodes WHERE status = 'running'
                 AND created_at < now() - make_interval(secs => $1::float8 / 1000)",
            )
            .bind(int(
                u64::try_from(older_than.as_millis()).unwrap_or(u64::MAX)
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| err(&e))
        })
    }

    fn reap_uncollected_detached(&self) -> BoxFuture<'_, Result<Reaped, StoreError>> {
        Box::pin(async move {
            // The parent's terminal set is Node's list: every status but
            // `running` and `contract_failed`.
            sqlx::query_as(
                "UPDATE swarm_nodes c SET status = 'cancelled',
                     error = 'detached_parent_terminated_without_collect', completed_at = now()
                 FROM swarm_nodes p
                 WHERE c.spawn_mode = 'detach' AND c.status = 'running' AND p.id = c.parent_node_id
                   AND p.status NOT IN ('running', 'contract_failed')
                 RETURNING c.id, c.parent_node_id",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| err(&e))
        })
    }

    fn append_event<'a>(
        &'a self,
        root_session_id: &'a str,
        node_id: &'a str,
        parent_node_id: Option<&'a str>,
        event: LedgerEvent,
        payload: Option<Value>,
    ) -> BoxFuture<'a, Result<i64, StoreError>> {
        Box::pin(async move {
            sqlx::query_scalar(
                "INSERT INTO run_events (run_id, subject, subject_id, parent_subject_id, event, payload)
                 VALUES ($1::uuid, 'swarm_node', $2, $3, $4::run_event_type, $5::jsonb) RETURNING seq",
            )
            .bind(root_session_id)
            .bind(node_id)
            .bind(parent_node_id)
            .bind(event.as_str())
            .bind(payload.as_ref().map(Value::to_string))
            .fetch_one(&self.pool)
            .await
            .map_err(|e| err(&e))
        })
    }

    fn events_by_root<'a>(
        &'a self,
        root_session_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LedgerRow>, StoreError>> {
        Box::pin(async move {
            let rows: Vec<EventRow> = sqlx::query_as(
                "SELECT seq, subject_id, parent_subject_id, event::text, payload::text,
                        (extract(epoch from created_at) * 1000)::bigint
                     FROM run_events WHERE run_id = $1::uuid AND subject = 'swarm_node'
                     ORDER BY seq",
            )
            .bind(root_session_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    Some(LedgerRow {
                        seq: r.0,
                        node_id: r.1,
                        parent_node_id: r.2,
                        event: LedgerEvent::parse(&r.3)?,
                        payload: r.4.and_then(|t| serde_json::from_str(&t).ok()),
                        created_at_ms: r.5,
                    })
                })
                .collect())
        })
    }

    fn roots_with_incomplete(&self) -> BoxFuture<'_, Result<Vec<String>, StoreError>> {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT DISTINCT s.run_id::text FROM run_events s
                 WHERE s.event = 'spawn' AND s.subject = 'swarm_node'
                   AND NOT EXISTS (
                     SELECT 1 FROM run_events t
                     WHERE t.subject_id = s.subject_id AND t.run_id = s.run_id
                       AND t.subject = 'swarm_node' AND t.event IN ('result', 'cancel', 'reconcile'))",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| err(&e))
        })
    }
}

/// `lookupCacheHit` over `swarm_nodes` (`findCacheHit` + `incrementCacheHits`):
/// the newest `completed` node of the root session with this brief hash.
impl SpawnCache for PgSwarmStore {
    fn lookup<'a>(
        &'a self,
        root_session_id: &'a str,
        brief_hash: &'a str,
    ) -> BoxFuture<'a, Result<Option<ChildResult>, String>> {
        Box::pin(async move {
            let hit: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT id, result::text FROM swarm_nodes
                 WHERE root_session_id = $1::uuid AND brief_hash = $2 AND status = 'completed'
                 ORDER BY completed_at DESC NULLS FIRST LIMIT 1",
            )
            .bind(root_session_id)
            .bind(brief_hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| err(&e))?;
            let Some((id, Some(result))) = hit else {
                return Ok(None);
            };
            // Atomic here; Node reads then writes the counter.
            sqlx::query("UPDATE swarm_nodes SET cache_hits = cache_hits + 1 WHERE id = $1")
                .bind(&id)
                .execute(&self.pool)
                .await
                .map_err(|e| err(&e))?;
            Ok(serde_json::from_str(&result)
                .ok()
                .and_then(|v| child_result_from_json(&v)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_json_round_trips() {
        let mut r = ChildResult::new(
            "n1".into(),
            ChildKind::Subagent,
            ChildStatus::Ok,
            Some("done".into()),
            42,
            Some("note".into()),
        );
        r.duration_ms = 7;
        let v = child_result_json(&r);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["spawnedChildren"], json!([]));
        assert_eq!(child_result_from_json(&v), Some(r));
    }

    #[test]
    fn preview_counts_utf16_units() {
        let s = "😀".repeat(2_001); // 4 002 units
        assert_eq!(brief_preview(&s).chars().count(), 2_000);
        assert_eq!(brief_preview("abc"), "abc");
    }
}
