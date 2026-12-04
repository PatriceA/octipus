//! Swarm receipts (`src/core/swarm/receipt.ts`): a framework-built audit of
//! what a child's tool calls actually did, assembled from the executor's
//! side-effect counters, never from the child's prose. Evidence that could
//! not be captured is listed in `unavailable` instead of defaulting to zero.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{ChildKind, ChildStatus, WorktreeReport};

/// `SideEffectCounters`: what a worker's tool executor observed over one run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SideEffectCounters {
    pub tool_calls: u64,
    pub files_changed: u64,
    pub commands_run: u64,
    pub approvals_required: u64,
    pub approvals_denied: u64,
    pub auto_approved: u64,
    pub permission_denials: u64,
    pub tool_errors: u64,
    /// Successful executions per tool name.
    pub by_name: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_refusals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertain_action_ids: Vec<String>,
}

impl SideEffectCounters {
    /// `mergeCounters`: a stage judged on what it and its children did.
    #[must_use]
    pub fn merge(&self, other: &Self) -> Self {
        let mut by_name = self.by_name.clone();
        for (name, n) in &other.by_name {
            *by_name.entry(name.clone()).or_default() += n;
        }
        let union = |a: &[String], b: &[String]| {
            let mut out: Vec<String> = Vec::new();
            for s in a.iter().chain(b) {
                if !out.contains(s) {
                    out.push(s.clone());
                }
            }
            out
        };
        Self {
            tool_calls: self.tool_calls + other.tool_calls,
            files_changed: self.files_changed + other.files_changed,
            commands_run: self.commands_run + other.commands_run,
            approvals_required: self.approvals_required + other.approvals_required,
            approvals_denied: self.approvals_denied + other.approvals_denied,
            auto_approved: self.auto_approved + other.auto_approved,
            permission_denials: self.permission_denials + other.permission_denials,
            tool_errors: self.tool_errors + other.tool_errors,
            by_name,
            policy_refusals: union(&self.policy_refusals, &other.policy_refusals),
            uncertain_action_ids: union(&self.uncertain_action_ids, &other.uncertain_action_ids),
        }
    }
}

/// `RECEIPT_NOT_CERTIFIED`: what a receipt does not assert.
pub const RECEIPT_NOT_CERTIFIED: [&str; 2] = ["correctness", "security"];

const NO_COUNTERS: &str = "sideEffects: worker did not expose tool-execution counters";

/// `SwarmReceipt` (schema version 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmReceipt {
    pub node_id: String,
    pub kind: ChildKind,
    pub status: ChildStatus,
    pub side_effects: SideEffectCounters,
    pub tokens_used: u64,
    pub tokens_cap: u64,
    pub duration_ms: u64,
    pub unavailable: Vec<String>,
    /// The child's own git worktree, when isolation gave it one.
    pub worktree: Option<WorktreeReport>,
}

impl SwarmReceipt {
    /// `buildReceipt`: `counters` is `None` when the worker exposed none (a
    /// CLI worker), which is reported as unavailable, not as zero.
    #[must_use]
    pub fn build(
        node_id: &str,
        kind: ChildKind,
        status: ChildStatus,
        counters: Option<SideEffectCounters>,
        tokens: (u64, u64),
        duration_ms: u64,
    ) -> Self {
        let unavailable = if counters.is_some() {
            Vec::new()
        } else {
            vec![NO_COUNTERS.to_owned()]
        };
        Self {
            node_id: node_id.to_owned(),
            kind,
            status,
            side_effects: counters.unwrap_or_default(),
            tokens_used: tokens.0,
            tokens_cap: tokens.1,
            duration_ms,
            unavailable,
            worktree: None,
        }
    }

    /// The receipt as Node persists it on `swarm_nodes.receipt`.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "schemaVersion": 1,
            "nodeId": self.node_id,
            "kind": self.kind.as_str(),
            "status": self.status.as_str(),
            "sideEffects": self.side_effects,
            "tokens": {"used": self.tokens_used, "cap": self.tokens_cap},
            "durationMs": self.duration_ms,
            "unavailable": self.unavailable,
            "notCertified": RECEIPT_NOT_CERTIFIED,
        });
        if let Some(w) = &self.worktree {
            v["worktree"] = serde_json::to_value(w).unwrap_or_default();
        }
        v
    }

    /// `formatReceiptBlock`, the line the parent reads beside the answer.
    #[must_use]
    pub fn block(&self) -> String {
        let s = &self.side_effects;
        let unavailable = if self.unavailable.is_empty() {
            String::new()
        } else {
            format!(" unavailable=\"{}\"", self.unavailable.join("; "))
        };
        format!(
            "\n<receipt toolCalls=\"{}\" filesChanged=\"{}\" commandsRun=\"{}\" toolErrors=\"{}\" denials=\"{}\"{unavailable}/>{}",
            s.tool_calls,
            s.files_changed,
            s.commands_run,
            s.tool_errors,
            s.permission_denials,
            self.worktree
                .as_ref()
                .map(WorktreeReport::block)
                .unwrap_or_default()
        )
    }
}
