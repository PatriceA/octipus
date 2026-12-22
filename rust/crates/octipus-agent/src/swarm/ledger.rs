//! The swarm ledger (`src/core/swarm/ledger.ts`): the append-only node
//! history in `run_events`, its deterministic replay and the idempotent
//! reconcile that marks nodes a crash left in flight terminal.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};

use super::store::{LedgerEvent, LedgerRow, StoreError, SwarmStore};

/// Reason recorded on nodes reconciled by a resume pass.
pub const RECONCILE_REASON: &str = "orphaned_at_resume";

/// A node as reconstructed by replay (`ReplayNode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayNode {
    pub node_id: String,
    pub parent_node_id: Option<String>,
    /// Terminal `swarm_node_status`, or `None` while in flight.
    pub status: Option<String>,
    pub spawn_seq: i64,
    pub last_seq: i64,
    pub last_event_at_ms: i64,
    pub topic_path: Option<String>,
    pub role: Option<String>,
    pub depth: Option<i64>,
}

/// `SwarmReplayState`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayState {
    pub nodes: HashMap<String, ReplayNode>,
    /// In first-seen order.
    pub incomplete: Vec<String>,
}

fn payload_str(p: Option<&Value>, key: &str) -> Option<String> {
    p?.get(key)?.as_str().map(str::to_owned)
}

/// `replayEvents`: fold seq-ordered events into the node set. A spawn after
/// its own terminal never resurrects the node; a terminal without a spawn
/// makes a stub.
#[must_use]
pub fn replay_events(events: &[LedgerRow]) -> ReplayState {
    let mut nodes: HashMap<String, ReplayNode> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for e in events {
        let p = e.payload.as_ref();
        if !nodes.contains_key(&e.node_id) {
            order.push(e.node_id.clone());
        }
        let existing = nodes.remove(&e.node_id);
        let node = if e.event == LedgerEvent::Spawn {
            let prev = existing.as_ref();
            ReplayNode {
                node_id: e.node_id.clone(),
                parent_node_id: e.parent_node_id.clone(),
                status: prev.and_then(|n| n.status.clone()),
                spawn_seq: prev.map_or(e.seq, |n| n.spawn_seq),
                last_seq: e.seq,
                last_event_at_ms: e.created_at_ms,
                topic_path: payload_str(p, "topicPath")
                    .or_else(|| prev.and_then(|n| n.topic_path.clone())),
                role: payload_str(p, "role").or_else(|| prev.and_then(|n| n.role.clone())),
                depth: p
                    .and_then(|v| v.get("depth"))
                    .and_then(Value::as_i64)
                    .or_else(|| prev.and_then(|n| n.depth)),
            }
        } else {
            let mut n = existing.unwrap_or_else(|| ReplayNode {
                node_id: e.node_id.clone(),
                parent_node_id: e.parent_node_id.clone(),
                status: None,
                spawn_seq: e.seq,
                last_seq: e.seq,
                last_event_at_ms: e.created_at_ms,
                topic_path: None,
                role: None,
                depth: None,
            });
            n.last_seq = e.seq;
            n.last_event_at_ms = e.created_at_ms;
            // A payload status of `in_flight` leaves the node in flight (Node
            // compares the status string, not the event).
            n.status = match payload_str(p, "status") {
                Some(s) if s == "in_flight" => None,
                Some(s) => Some(s),
                None if e.event == LedgerEvent::Result => Some("completed".to_owned()),
                None => Some("cancelled".to_owned()),
            };
            n
        };
        nodes.insert(e.node_id.clone(), node);
    }
    let incomplete = order
        .into_iter()
        .filter(|id| nodes.get(id).is_some_and(|n| n.status.is_none()))
        .collect();
    ReplayState { nodes, incomplete }
}

/// `ReconcileAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileAction {
    pub node_id: String,
    pub parent_node_id: Option<String>,
}

/// `computeReconciliation`: every in-flight node whose last event is at least
/// `older_than` old (a live sibling process may own a younger one). A zero
/// threshold takes them all.
#[must_use]
pub fn compute_reconciliation(
    state: &ReplayState,
    older_than: Duration,
    now_ms: i64,
) -> Vec<ReconcileAction> {
    let older = i64::try_from(older_than.as_millis()).unwrap_or(i64::MAX);
    state
        .incomplete
        .iter()
        .filter_map(|id| {
            let n = state.nodes.get(id);
            if older > 0 && n.is_some_and(|n| now_ms - n.last_event_at_ms < older) {
                return None;
            }
            Some(ReconcileAction {
                node_id: id.clone(),
                parent_node_id: n.and_then(|n| n.parent_node_id.clone()),
            })
        })
        .collect()
}

/// `SwarmLedger` over a store.
pub struct SwarmLedger<'a> {
    store: &'a dyn SwarmStore,
    /// The reconcile age guard (`swarm.orphanReaperIntervalMs`).
    older_than: Duration,
}

impl<'a> SwarmLedger<'a> {
    #[must_use]
    pub const fn new(store: &'a dyn SwarmStore, older_than: Duration) -> Self {
        Self { store, older_than }
    }

    /// `recordSpawn`: the durable start of the node's bracket. Not best
    /// effort: a node with no recorded start is invisible to every recovery
    /// path, so the caller must not run it.
    ///
    /// # Errors
    /// The append failed.
    pub async fn record_spawn(
        &self,
        root: &str,
        node: &str,
        parent: Option<&str>,
        topic_path: &str,
        role: &str,
        depth: u8,
    ) -> Result<(), StoreError> {
        self.store
            .append_event(
                root,
                node,
                parent,
                LedgerEvent::Spawn,
                Some(json!({ "topicPath": topic_path, "role": role, "depth": depth })),
            )
            .await
            .map(drop)
    }

    /// `recordTerminal`, best effort (a lost terminal only makes the next
    /// reconcile cancel the node).
    pub async fn record_terminal(
        &self,
        root: &str,
        node: &str,
        parent: Option<&str>,
        status: &str,
    ) {
        let event = if status == "cancelled" {
            LedgerEvent::Cancel
        } else {
            LedgerEvent::Result
        };
        self.safe_append(root, node, parent, event, json!({ "status": status }))
            .await;
    }

    /// `replay`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn replay(&self, root: &str) -> Result<ReplayState, StoreError> {
        Ok(replay_events(&self.store.events_by_root(root).await?))
    }

    /// `reconcile`: append a `reconcile` event for each old enough in-flight
    /// node, then flip its row to `cancelled` if still `running`. A second
    /// pass finds nothing. Returns the reconciled ids.
    ///
    /// # Errors
    /// The replay read failed.
    pub async fn reconcile(&self, root: &str, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let state = self.replay(root).await?;
        let actions = compute_reconciliation(&state, self.older_than, now_ms);
        for a in &actions {
            // The durable decision first, even if the row flip fails.
            self.safe_append(
                root,
                &a.node_id,
                a.parent_node_id.as_deref(),
                LedgerEvent::Reconcile,
                json!({ "status": "cancelled", "reason": RECONCILE_REASON }),
            )
            .await;
            if let Err(err) = self
                .store
                .cancel_if_running(&a.node_id, RECONCILE_REASON)
                .await
            {
                tracing::error!(%err, node_id = %a.node_id, "Swarm ledger reconcile — failed to flip node status (event already recorded)");
            }
        }
        if !actions.is_empty() {
            tracing::warn!(root_session_id = %root, reconciled = actions.len(), "Swarm ledger reconcile — marked in-flight nodes terminal");
        }
        Ok(actions.into_iter().map(|a| a.node_id).collect())
    }

    /// `reconcileAllIncomplete`, run once at boot: `(roots, reconciled)`.
    pub async fn reconcile_all_incomplete(&self, now_ms: i64) -> (usize, usize) {
        let roots = match self.store.roots_with_incomplete().await {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(%err, "Swarm ledger reconcile — failed to list incomplete roots");
                return (0, 0);
            }
        };
        let (mut done, mut reconciled) = (0, 0);
        for root in roots {
            match self.reconcile(&root, now_ms).await {
                Ok(ids) => {
                    done += 1;
                    reconciled += ids.len();
                }
                Err(err) => {
                    tracing::error!(%err, root_session_id = %root, "Swarm ledger reconcile — root failed, continuing");
                }
            }
        }
        (done, reconciled)
    }

    async fn safe_append(
        &self,
        root: &str,
        node: &str,
        parent: Option<&str>,
        event: LedgerEvent,
        payload: Value,
    ) {
        if let Err(err) = self
            .store
            .append_event(root, node, parent, event, Some(payload))
            .await
        {
            tracing::error!(%err, node_id = %node, event = event.as_str(), "Swarm ledger append failed — continuing (ledger is a durability aid, not on the critical path)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: i64, node: &str, event: LedgerEvent, at: i64, payload: Option<Value>) -> LedgerRow {
        LedgerRow {
            seq,
            node_id: node.into(),
            parent_node_id: Some("root".into()),
            event,
            payload,
            created_at_ms: at,
        }
    }

    #[test]
    fn fold_matches_node_rules() {
        let events = [
            ev(
                1,
                "a",
                LedgerEvent::Spawn,
                0,
                Some(json!({"role": "r", "depth": 1})),
            ),
            ev(2, "b", LedgerEvent::Spawn, 0, None),
            ev(
                3,
                "a",
                LedgerEvent::Result,
                10,
                Some(json!({"status": "timeout"})),
            ),
            // Late spawn after its own terminal must not resurrect.
            ev(4, "a", LedgerEvent::Spawn, 11, None),
            ev(5, "c", LedgerEvent::Cancel, 12, None), // stub, no spawn
            ev(6, "d", LedgerEvent::Spawn, 990, None),
        ];
        let s = replay_events(&events);
        assert_eq!(s.nodes["a"].status.as_deref(), Some("timeout"));
        assert_eq!(s.nodes["a"].spawn_seq, 1);
        assert_eq!(s.nodes["a"].role.as_deref(), Some("r"));
        assert_eq!(s.nodes["c"].status.as_deref(), Some("cancelled"));
        assert_eq!(s.incomplete, ["b", "d"]);
        let acts = compute_reconciliation(&s, Duration::from_millis(100), 1_000);
        assert_eq!(acts.len(), 1, "d is too young");
        assert_eq!(acts[0].node_id, "b");
        assert_eq!(compute_reconciliation(&s, Duration::ZERO, 0).len(), 2);
    }
}
