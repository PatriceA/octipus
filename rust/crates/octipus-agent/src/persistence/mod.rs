//! What the agent registry writes to Postgres, as Node's `AgentManager` and
//! `AgentWorker` do (`src/core/agent-manager.ts`, `agent-worker.ts`,
//! `src/db/repositories/agent-repository.ts`, `agent-event-repository.ts`):
//!
//! - on spawn: the `activeAgentId` / `currentTopic` session keys, the
//!   `agent_spawned` audit row and the `agents` row (status `running`);
//! - per buffered event: one `agent_events` row (not streamed text, not for
//!   content-storage-off sessions), stamped with the turn's `run_id`;
//! - at the terminal transition: the `agents` update and the
//!   `agent_completed` / `agent_failed` audit row (a stop is not audited);
//! - a stop of an id not in memory: the zombie row marked `stopped`;
//! - a cascading stop: every `swarm_nodes` descendant cancelled and its
//!   in-memory worker stopped.
//!
//! Node fires most of these and forgets them; here one writer task applies
//! them in order, so the rows of one agent land in emission order and a
//! caller can [`AgentPersistence::flush`]. A failed write is logged, never
//! returned: persistence must not fail a turn.
//!
//! Also here: the boot pass ([`boot`]: orphaned permission requests, stale
//! agent rows, old events, the swarm reaper and ledger reconcile), the root
//! turn's `swarm_nodes` row ([`create_root_node`]), `resolveAgentOrigin`, and
//! [`HubSwarmEvents`] (swarm events to the gateway hub).

use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::Utc;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};

use crate::agent_manager::{
    AgentContext, AgentEvent, AgentHandle, AgentManager, AgentStatus, SpawnOptions,
    WeakAgentManager,
};
use crate::hub::{Hub, NewEvent};
use crate::permissions::PermissionManager;
use crate::swarm::{
    BriefKey, NodeBudget, NodeUpdate, PgSwarmStore, SwarmEvent, SwarmEvents, SwarmStore,
    WorktreeSweep, start_at_boot, task_fingerprint,
};

/// The zombie-row error (`stop()` of an id not in memory).
pub const ZOMBIE_STOP_ERROR: &str = "Stopped manually (not in memory)";
/// The boot sweep's error on rows left `running` by a previous process.
pub const STALE_AGENT_ERROR: &str = "Stale: backend restarted while agent was running";
/// What the chat says of a turn the previous process left unfinished.
pub const INTERRUPTED_RESPONSE: &str = "Octipus was restarted while I was working on this, so I did not finish it. Tell me to continue if you still need it.";
/// The error a DB cascade stamps on a cancelled descendant node.
pub const CASCADE_ERROR: &str = "cascade_cancelled_from_ancestor";

enum Write {
    Spawned {
        ctx: AgentContext,
        metadata: Value,
        origin: Option<Value>,
    },
    Event {
        event: AgentEvent,
        ctx: AgentContext,
    },
    Terminal(Terminal),
    Zombie(String),
    Cascade(String),
    Flush(oneshot::Sender<()>),
}

struct Terminal {
    ctx: AgentContext,
    status: AgentStatus,
    iterations: u64,
    total_tokens: u64,
    billable_tokens: u64,
    duration_ms: i64,
    error: Option<String>,
}

/// The registry's write path; cheap to clone.
#[derive(Clone)]
pub struct AgentPersistence {
    tx: mpsc::UnboundedSender<Write>,
}

impl std::fmt::Debug for AgentPersistence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentPersistence").finish_non_exhaustive()
    }
}

fn int(v: u64) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

impl AgentPersistence {
    /// Start the writer on the current tokio runtime and attach it to
    /// `manager`. Returns `None` when the manager already has persistence.
    #[must_use]
    pub fn attach(pool: PgPool, manager: &AgentManager) -> Option<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let persist = Self { tx };
        if !manager.set_persistence(persist.clone()) {
            return None;
        }
        tokio::spawn(writer(pool, rx, manager.downgrade()));
        Some(persist)
    }

    fn send(&self, write: Write) {
        // The writer only ends with the runtime; a write after that is lost
        // as Node's fire-and-forget writes are at exit.
        if self.tx.send(write).is_err() {
            tracing::debug!("agent persistence writer gone; write dropped");
        }
    }

    pub(crate) fn spawned(&self, ctx: &AgentContext, opts: SpawnOptions) {
        let mut metadata = Map::new();
        metadata.insert("root".into(), json!(ctx.root));
        if let Some(name) = &ctx.model_name {
            metadata.insert("modelName".into(), json!(name));
        }
        if opts.model_from_workspace {
            metadata.insert("modelSource".into(), json!("workspace"));
        }
        if opts.companion_briefing {
            metadata.insert("companionBriefing".into(), json!(true));
        }
        if let Some(id) = opts.delegation_dispatch_id {
            metadata.insert("delegationDispatchId".into(), json!(id));
        }
        self.send(Write::Spawned {
            ctx: ctx.clone(),
            metadata: Value::Object(metadata),
            origin: opts.origin,
        });
    }

    pub(crate) fn event(&self, event: &AgentEvent, ctx: &AgentContext) {
        self.send(Write::Event {
            event: event.clone(),
            ctx: ctx.clone(),
        });
    }

    pub(crate) fn terminal(&self, handle: &AgentHandle, status: AgentStatus, error: Option<&str>) {
        let ctx = handle.context();
        let duration_ms =
            (ctx.completed_at.unwrap_or_else(Utc::now) - ctx.created_at).num_milliseconds();
        self.send(Write::Terminal(Terminal {
            ctx,
            status,
            iterations: handle.iteration(),
            total_tokens: handle.total_tokens(),
            billable_tokens: handle.billable_tokens(),
            duration_ms,
            error: error.map(str::to_owned),
        }));
    }

    pub(crate) fn zombie_stopped(&self, agent_id: &str) {
        self.send(Write::Zombie(agent_id.to_owned()));
    }

    pub(crate) fn cascade_from_db(&self, agent_id: &str) {
        self.send(Write::Cascade(agent_id.to_owned()));
    }

    /// Wait until every write queued before this call is applied.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        self.send(Write::Flush(tx));
        let _ = rx.await;
    }
}

async fn writer(pool: PgPool, mut rx: mpsc::UnboundedReceiver<Write>, manager: WeakAgentManager) {
    while let Some(write) = rx.recv().await {
        let result = match write {
            Write::Flush(done) => {
                let _ = done.send(());
                Ok(())
            }
            Write::Spawned {
                ctx,
                metadata,
                origin,
            } => write_spawned(&pool, &ctx, metadata, origin).await,
            Write::Event { event, ctx } => write_event(&pool, &event, &ctx).await,
            Write::Terminal(t) => write_terminal(&pool, &t).await,
            Write::Zombie(id) => sqlx::query(
                "UPDATE agents SET status = 'stopped', error = $2, completed_at = now()
                  WHERE id = $1 AND status = 'running'",
            )
            .bind(&id)
            .bind(ZOMBIE_STOP_ERROR)
            .execute(&pool)
            .await
            .map(drop),
            Write::Cascade(root) => {
                cascade_stop_from_db(&pool, &root, &manager).await;
                Ok(())
            }
        };
        if let Err(err) = result {
            tracing::error!(%err, "background task failed in agent-manager");
        }
    }
}

async fn write_spawned(
    pool: &PgPool,
    ctx: &AgentContext,
    metadata: Value,
    origin: Option<Value>,
) -> Result<(), sqlx::Error> {
    // Node awaits these inside `spawn` (a failure fails the spawn); a
    // registered Rust agent already runs, so each is best effort.
    for (key, value) in [("activeAgentId", &ctx.id), ("currentTopic", &ctx.topic)] {
        let r = sqlx::query(
            "UPDATE sessions SET context = jsonb_set(coalesce(context, '{}'::jsonb), ARRAY[$2::text], to_jsonb($3::text), true),
                 updated_at = now() WHERE id::text = $1",
        )
        .bind(&ctx.session_id)
        .bind(key)
        .bind(value)
        .execute(pool)
        .await;
        logged(r.map(drop), "session context key");
    }
    logged(
        audit(
            pool,
            &ctx.user_id,
            "agent_spawned",
            &ctx.id,
            &ctx.session_id,
            json!({"topic": ctx.topic}),
        )
        .await,
        "agent_spawned audit",
    );
    let source = origin
        .as_ref()
        .and_then(|o| o.get("source"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    // The in-memory createdAt, not the column default: the row must agree
    // with the agent's own clock.
    let inserted = sqlx::query(
        "INSERT INTO agents (id, session_id, user_id, workspace_id, funding, role, model, topic, metadata,
             status, created_at, source, origin)
         VALUES ($1, $2::uuid, $3, $4::uuid, $5, $6, $7, $8, $9::jsonb, 'running', $10::timestamptz, $11, $12::jsonb)",
    )
    .bind(&ctx.id)
    .bind(&ctx.session_id)
    .bind(&ctx.user_id)
    .bind(&ctx.workspace_id)
    .bind(ctx.funding.as_deref().unwrap_or("own"))
    .bind(&ctx.role)
    .bind(&ctx.model)
    .bind(&ctx.topic)
    .bind(metadata.to_string())
    .bind(ctx.created_at.to_rfc3339())
    .bind(source)
    .bind(origin.map(|o| o.to_string()))
    .execute(pool)
    .await;
    if let Err(err) = inserted {
        tracing::error!(%err, agent_id = %ctx.id, "Failed to persist agent record");
    }
    Ok(())
}

async fn write_event(
    pool: &PgPool,
    event: &AgentEvent,
    ctx: &AgentContext,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO agent_events (agent_id, session_id, user_id, workspace_id, run_id, type, data, created_at)
         VALUES ($1, $2, $3, $4::uuid, $5, $6, $7::jsonb, $8::timestamptz)",
    )
    .bind(&event.agent_id)
    .bind(&ctx.session_id)
    .bind(&ctx.user_id)
    .bind(&ctx.workspace_id)
    .bind(&ctx.run_id)
    .bind(event.kind.as_str())
    .bind(crate::text::storable_json(&event.data))
    // Its cursor while it is in memory (`BufferedEvent::seq`).
    .bind(event.timestamp.to_rfc3339())
    .execute(pool)
    .await
    .map(drop)
}

async fn write_terminal(pool: &PgPool, t: &Terminal) -> Result<(), sqlx::Error> {
    let status = match t.status {
        AgentStatus::Completed => "completed",
        AgentStatus::Failed => "failed",
        _ => "stopped",
    };
    let duration = i64::from(i32::try_from(t.duration_ms).unwrap_or(i32::MAX));
    // Audit before the row, as the worker does; its failure is only logged.
    let audited = match t.status {
        AgentStatus::Completed => {
            audit(pool, &t.ctx.user_id, "agent_completed", &t.ctx.id, &t.ctx.session_id, json!({
                "durationMs": duration, "iterations": t.iterations, "totalTokensUsed": t.total_tokens,
                "model": t.ctx.model, "role": t.ctx.role, "duration": duration,
            }))
            .await
        }
        AgentStatus::Failed => {
            audit(pool, &t.ctx.user_id, "agent_failed", &t.ctx.id, &t.ctx.session_id, json!({
                "error": t.error, "iteration": t.iterations, "elapsedMs": duration,
                "totalTokensUsed": t.total_tokens, "model": t.ctx.model, "role": t.ctx.role,
            }))
            .await
        }
        _ => Ok(()),
    };
    logged(audited, "agent terminal audit");
    // Drizzle skips an undefined `error`: a stop keeps the stored one.
    sqlx::query(
        "UPDATE agents SET status = $2::agent_status, iterations = $3, total_tokens = $4, billable_tokens = $5,
             duration_ms = $6, error = COALESCE($7, error), completed_at = now() WHERE id = $1",
    )
    .bind(&t.ctx.id)
    .bind(status)
    .bind(int(t.iterations))
    .bind(int(t.total_tokens))
    .bind(int(t.billable_tokens))
    .bind(i32::try_from(duration).unwrap_or(i32::MAX))
    .bind(t.error.as_deref().map(crate::text::storable))
    .execute(pool)
    .await
    .map(drop)
}

fn logged(r: Result<(), sqlx::Error>, what: &str) {
    if let Err(err) = r {
        tracing::error!(%err, what, "agent persistence write failed");
    }
}

/// `auditRepository.log` for an agent row; a session id that is not a UUID
/// is left out (the column is a uuid).
async fn audit(
    pool: &PgPool,
    user_id: &str,
    action: &str,
    agent_id: &str,
    session_id: &str,
    details: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
         VALUES ($1, $2::audit_action, 'agent', $3, $4::uuid, $5::jsonb)",
    )
    .bind(user_id)
    .bind(action)
    .bind(agent_id)
    .bind(uuid::Uuid::try_parse(session_id).ok().map(|_| session_id))
    .bind(crate::text::storable_json(&details))
    .execute(pool)
    .await
    .map(drop)
}

/// `cascadeStopFromDb`: walk `swarm_nodes.parent_node_id` from `root`,
/// stopping every in-memory descendant and cancelling its row. Best effort.
async fn cascade_stop_from_db(pool: &PgPool, root: &str, manager: &WeakAgentManager) {
    let mut visited = std::collections::HashSet::from([root.to_owned()]);
    let mut queue = std::collections::VecDeque::from([root.to_owned()]);
    while let Some(parent) = queue.pop_front() {
        let children: Vec<(String,)> =
            match sqlx::query_as("SELECT id FROM swarm_nodes WHERE parent_node_id = $1")
                .bind(&parent)
                .fetch_all(pool)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::debug!(%err, root, "cascadeStopFromDb skipped");
                    return;
                }
            };
        for (id,) in children {
            if !visited.insert(id.clone()) {
                continue;
            }
            queue.push_back(id.clone());
            // The DB walk is already transitive: no recursion here.
            if let Some(agent) = manager.upgrade().and_then(|m| m.get(&id)) {
                agent.stop(CASCADE_ERROR);
            }
            let _ = sqlx::query(
                "UPDATE swarm_nodes SET status = 'cancelled', error = $2, completed_at = now() WHERE id = $1",
            )
            .bind(&id)
            .bind(CASCADE_ERROR)
            .execute(pool)
            .await;
        }
    }
}

/// The root turn's `swarm_nodes` row (`root-runner.ts`): kind `root`, depth
/// 0, the root budget's caps, the brief preview (4000 UTF-16 units).
/// `user_id`, `workspace_id` stay NULL as in Node. Best effort.
pub async fn create_root_node(
    pool: &PgPool,
    agent_id: &str,
    session_id: &str,
    role: &str,
    model: &str,
    budget: &NodeBudget,
    message: &str,
) {
    let hash = task_fingerprint(&BriefKey {
        topic_path: "root",
        task_brief: message,
        input_artifacts: &[],
        fork: false,
    });
    let preview: String = {
        let mut units = 0;
        message
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= crate::swarm::TASK_BRIEF_PREVIEW_MAX
            })
            .collect()
    };
    let r = sqlx::query(
        "INSERT INTO swarm_nodes (id, root_session_id, parent_node_id, depth, kind, role, expert_id, topic_path,
             subtopic, model, status, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, task_brief_preview)
         VALUES ($1, $2::uuid, NULL, 0, 'root', $3, NULL, 'root', NULL, $4, 'running', $5, $6, $7, $8, $9)",
    )
    .bind(agent_id)
    .bind(session_id)
    .bind(role)
    .bind(model)
    .bind(i32::try_from(budget.tokens_cap).unwrap_or(i32::MAX))
    .bind(i32::try_from(budget.wall_cap.as_millis()).unwrap_or(i32::MAX))
    .bind(i32::try_from(budget.fan_out_cap).unwrap_or(i32::MAX))
    .bind(hash)
    .bind(preview)
    .execute(pool)
    .await;
    if let Err(err) = r {
        tracing::debug!(%err, agent_id, "root swarm_node persist skipped");
    }
}

/// The root node's terminal update (`completed`, `cancelled`, `budget`,
/// `tool_error`). Best effort.
pub async fn finish_root_node(
    store: &PgSwarmStore,
    agent_id: &str,
    status: &'static str,
    tokens_used: u64,
    error: Option<String>,
) {
    let update = NodeUpdate {
        status,
        tokens_used,
        result: None,
        error,
    };
    if let Err(err) = store.update_status(agent_id, &update).await {
        tracing::debug!(%err, agent_id, "root swarm_node update skipped");
    }
}

/// `agentRepository.cleanupStale`: rows left `running` by a previous
/// process are `failed`. Returns how many. The chat of a turn among them that
/// has no answer says so; the turn itself can no longer.
///
/// # Errors
/// The update failed.
pub async fn cleanup_stale_agents(pool: &PgPool) -> Result<u64, sqlx::Error> {
    // The turn's own user row names its agent and conversation (a branch of
    // the chat holds a copy); a private turn's is internal.
    // ponytail: with several processes this also fails, and answers for, the
    // turns of the others; give agent rows an owner process if that is used.
    let stale: i64 = sqlx::query_scalar(
        "WITH stale AS (
             UPDATE agents SET status = 'failed', error = $1, completed_at = now()
              WHERE status = 'running' RETURNING id, session_id
         ), told AS (
             INSERT INTO messages (session_id, role, content, agent_id, metadata)
             SELECT u.session_id, 'assistant', $2, s.id, jsonb_strip_nulls(jsonb_build_object(
                        'interrupted', true, 'sessionGeneration', u.metadata->'sessionGeneration'))
               FROM stale s
               JOIN LATERAL (
                   SELECT session_id, metadata FROM messages
                    WHERE agent_id = s.id AND session_id = s.session_id AND role = 'user'
                      AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
                    ORDER BY created_at LIMIT 1) u ON true
              WHERE NOT EXISTS (
                   SELECT 1 FROM messages WHERE agent_id = s.id AND session_id = s.session_id AND role = 'assistant'
                      AND coalesce(metadata->>'kind', '') <> 'progress')
         )
         SELECT count(*) FROM stale",
    )
    .bind(STALE_AGENT_ERROR)
    .bind(INTERRUPTED_RESPONSE)
    .fetch_one(pool)
    .await?;
    Ok(stale.unsigned_abs())
}

/// `agentEventRepository.deleteOlderThan`.
///
/// # Errors
/// The delete failed.
pub async fn delete_events_older_than(
    pool: &PgPool,
    cutoff: chrono::DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM agent_events WHERE created_at < $1::timestamptz")
            .bind(cutoff.to_rfc3339())
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// What the boot pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootReport {
    pub released_permission_requests: usize,
    pub stale_agents: u64,
    pub deleted_events: u64,
    /// The ledger reconcile's `(roots, reconciled)`.
    pub resumed: (usize, usize),
}

/// The agent half of Node's boot (`src/index.ts`, `gateway.start()`), in its
/// order: release permission requests orphaned by the restart, fail stale
/// `running` agent rows, delete events older than a day, then the swarm
/// reaper's first pass and the ledger reconcile ([`start_at_boot`]). Errors
/// are logged; the boot goes on. Returns the periodic reaper task.
///
/// Like [`start_at_boot`], call only from the process whose `manager` runs
/// the swarm's agents.
pub async fn boot<F, Fut>(
    pool: &PgPool,
    manager: &AgentManager,
    permissions: Option<&PermissionManager>,
    settings: F,
    every: Duration,
) -> (tokio::task::JoinHandle<()>, BootReport)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = (Duration, Option<WorktreeSweep>)> + Send,
{
    let mut report = BootReport::default();
    if let Some(pm) = permissions {
        match pm.release_orphaned_requests().await {
            Ok(n) => report.released_permission_requests = n,
            Err(err) => tracing::error!(%err, "Could not release orphaned permission requests"),
        }
    }
    match cleanup_stale_agents(pool).await {
        Ok(n) => report.stale_agents = n,
        Err(err) => tracing::error!(%err, "Stale agent cleanup failed"),
    }
    report.deleted_events = delete_events_older_than(pool, Utc::now() - chrono::TimeDelta::days(1))
        .await
        .unwrap_or(0);
    let store = Arc::new(PgSwarmStore::new(pool.clone()));
    let (task, resumed) = start_at_boot(
        store,
        Arc::new(manager.clone()),
        settings,
        every,
        Utc::now().timestamp_millis(),
    )
    .await;
    report.resumed = resumed;
    (task, report)
}

/// The ambient origin an entry point sets (`AmbientOrigin`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmbientOrigin {
    pub source: Option<String>,
    pub channel: Option<String>,
    pub hook_id: Option<String>,
    pub hook_name: Option<String>,
    pub pipeline_id: Option<String>,
    pub goal_id: Option<String>,
}

/// `sourceForChannel`.
#[must_use]
pub fn source_for_channel(channel: Option<&str>, trigger: &str) -> &'static str {
    match channel {
        Some("heartbeat") => "heartbeat",
        Some("hook" | "cron") => "schedule",
        Some("monitor") => "monitor",
        Some("room" | "remote-room") => "room",
        _ if matches!(trigger, "room" | "listen") => "room",
        Some("telegram" | "slack" | "discord" | "mattermost" | "teams" | "whatsapp" | "email") => {
            "channel"
        }
        _ if trigger == "schedule" => "schedule",
        _ if trigger == "monitor" => "monitor",
        _ => "chat",
    }
}

/// `resolveAgentOrigin`: a child is `spawned`; otherwise the ambient
/// source, a pipeline, a Companion goal, or the channel's source.
#[must_use]
pub fn resolve_agent_origin(
    parent_agent_id: Option<&str>,
    trigger: &str,
    channel: Option<&str>,
    ambient: &AmbientOrigin,
) -> Value {
    let channel = ambient.channel.as_deref().or(channel);
    let source = if parent_agent_id.is_some() {
        "spawned".to_owned()
    } else if let Some(s) = &ambient.source {
        s.clone()
    } else if ambient.pipeline_id.is_some() {
        "pipeline".into()
    } else if ambient.goal_id.is_some() {
        "companion".into()
    } else {
        source_for_channel(channel, trigger).into()
    };
    let mut o = Map::new();
    o.insert("source".into(), json!(source));
    for (k, v) in [
        ("channel", channel),
        ("hookId", ambient.hook_id.as_deref()),
        ("hookName", ambient.hook_name.as_deref()),
        ("pipelineId", ambient.pipeline_id.as_deref()),
        ("goalId", ambient.goal_id.as_deref()),
    ] {
        if let Some(v) = v {
            o.insert(k.into(), json!(v));
        }
    }
    Value::Object(o)
}

/// Swarm events onto the gateway hub (`hub.publishEvent`).
#[derive(Debug, Clone)]
pub struct HubSwarmEvents(pub Weak<Hub>);

impl SwarmEvents for HubSwarmEvents {
    fn publish(&self, event: SwarmEvent) {
        if let Some(hub) = self.0.upgrade() {
            hub.publish_event(NewEvent::new(
                event.kind,
                event.source,
                event.user_id.as_deref(),
                Some(&event.session_id),
                event.payload,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_resolves_like_node() {
        let none = AmbientOrigin::default();
        assert_eq!(
            resolve_agent_origin(None, "user", Some("webchat"), &none),
            json!({"source": "chat", "channel": "webchat"})
        );
        assert_eq!(
            resolve_agent_origin(Some("p"), "user", Some("api"), &none),
            json!({"source": "spawned", "channel": "api"})
        );
        assert_eq!(
            resolve_agent_origin(None, "user", Some("slack"), &none)["source"],
            "channel"
        );
        assert_eq!(
            resolve_agent_origin(None, "room", None, &none),
            json!({"source": "room"})
        );
        let hook = AmbientOrigin {
            channel: Some("hook".into()),
            hook_id: Some("h1".into()),
            ..AmbientOrigin::default()
        };
        assert_eq!(
            resolve_agent_origin(None, "user", Some("api"), &hook),
            json!({"source": "schedule", "channel": "hook", "hookId": "h1"})
        );
        let pipe = AmbientOrigin {
            pipeline_id: Some("p1".into()),
            ..AmbientOrigin::default()
        };
        assert_eq!(
            resolve_agent_origin(None, "schedule", None, &pipe),
            json!({"source": "pipeline", "pipelineId": "p1"})
        );
    }
}
