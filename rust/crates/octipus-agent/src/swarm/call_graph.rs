//! The swarm call graph (`src/core/swarm/call-graph.ts`): task-brief
//! fingerprints deduplicated across one root session's tree, the
//! ancestor-topic check, and the per-node escalation allowance. One graph per
//! root session ([`CallGraphs`]), so sessions (and users) never dedup against
//! each other.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

/// JS `\s` and `String.prototype.trim`'s set (`WhiteSpace` + `LineTerminator`).
/// Not `char::is_whitespace`: that adds U+0085 and drops U+FEFF.
pub(super) fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `a.localeCompare`-free JS default sort: UTF-16 code-unit order.
fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The identity-defining fields of a `TaskBrief`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BriefKey<'a> {
    pub topic_path: &'a str,
    pub task_brief: &'a str,
    /// `inputArtifacts[].ref`.
    pub input_artifacts: &'a [String],
    pub fork: bool,
}

/// `taskFingerprint`: SHA-256 hex over topic path, the whitespace-collapsed
/// lower-cased brief, the sorted artifact refs and the fork flag.
#[must_use]
pub fn task_fingerprint(brief: &BriefKey<'_>) -> String {
    let mut normalized = String::with_capacity(brief.task_brief.len());
    let mut in_space = false;
    for c in brief.task_brief.trim_matches(js_space).chars() {
        if js_space(c) {
            if !in_space {
                normalized.push(' ');
            }
            in_space = true;
        } else {
            normalized.push(c);
            in_space = false;
        }
    }
    let mut refs: Vec<&str> = brief.input_artifacts.iter().map(String::as_str).collect();
    refs.sort_by(|a, b| utf16_cmp(a, b));
    let key = format!(
        "{}|{}|{}{}",
        brief.topic_path,
        normalized.to_lowercase(),
        refs.join(","),
        if brief.fork { "|fork" } else { "" }
    );
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

/// `buildTopicPath`: the non-empty parts, each trimmed, joined by ` / `.
#[must_use]
pub fn build_topic_path(parent: &str, topic: &str, subtopic: &str) -> String {
    [parent, topic, subtopic]
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.trim_matches(js_space))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// `CallGraphNode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNode {
    pub id: String,
    pub parent_node_id: Option<String>,
    pub topic_path: String,
    pub role: String,
    /// Empty for a root.
    pub brief_hash: String,
    pub expert_id: Option<String>,
    pub escalation_used: bool,
}

/// `DuplicateSpawnError`'s payload: the brief is refused and the parent told
/// where the work already is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicate {
    pub topic_path: String,
    pub existing_node_id: Option<String>,
    pub parent_notice: String,
}

#[derive(Debug, Default)]
struct State {
    nodes: HashMap<String, GraphNode>,
    fingerprints: HashSet<String>,
}

impl State {
    fn owner_of(&self, fp: &str) -> Option<&GraphNode> {
        self.nodes.values().find(|n| n.brief_hash == fp)
    }
}

/// `SwarmCallGraph`: one root session's tree.
#[derive(Debug)]
pub struct CallGraph {
    pub root_session_id: String,
    state: Mutex<State>,
}

impl CallGraph {
    #[must_use]
    pub fn new(root_session_id: impl Into<String>) -> Self {
        Self {
            root_session_id: root_session_id.into(),
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every critical section leaves the maps consistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `registerRoot`; idempotent on the same id.
    pub fn register_root(&self, id: &str, topic_path: &str, role: &str) {
        self.lock()
            .nodes
            .entry(id.to_owned())
            .or_insert_with(|| GraphNode {
                id: id.to_owned(),
                parent_node_id: None,
                topic_path: topic_path.to_owned(),
                role: role.to_owned(),
                brief_hash: String::new(),
                expert_id: None,
                escalation_used: false,
            });
    }

    /// `checkSpawn`: refuse a fingerprint already live in the graph, or a
    /// topic path equal to the parent's or any ancestor's; otherwise reserve
    /// the fingerprint (so a same-instant identical spawn is refused) and
    /// return it. The caller releases it if the spawn is refused before
    /// [`Self::register`].
    ///
    /// # Errors
    ///
    /// [`Duplicate`] with the parent's notice when the brief is refused.
    pub fn check_spawn(&self, parent_id: &str, brief: &BriefKey<'_>) -> Result<String, Duplicate> {
        let fingerprint = task_fingerprint(brief);
        let topic = brief.topic_path;
        let mut s = self.lock();
        if s.fingerprints.contains(&fingerprint) {
            let existing = s.owner_of(&fingerprint).map(|n| n.id.clone());
            let parent_notice = match &existing {
                Some(id) => {
                    format!("Subtopic \"{topic}\" already handled by node {id}. Use its result.")
                }
                None => {
                    format!("Subtopic \"{topic}\" is already in flight elsewhere in the swarm.")
                }
            };
            return Err(Duplicate {
                topic_path: topic.to_owned(),
                existing_node_id: existing,
                parent_notice,
            });
        }
        if let Some(parent) = s.nodes.get(parent_id)
            && parent.topic_path == topic
        {
            return Err(Duplicate {
                topic_path: topic.to_owned(),
                existing_node_id: Some(parent.id.clone()),
                parent_notice: format!(
                    "Subtopic \"{topic}\" is identical to parent {}'s topic. \
                     Refine the subtopic or synthesize without re-spawning.",
                    parent.id
                ),
            });
        }
        if let Some(ancestor) = walk_ancestors(&s, parent_id).find(|a| a.topic_path == topic) {
            return Err(Duplicate {
                topic_path: topic.to_owned(),
                existing_node_id: Some(ancestor.id.clone()),
                parent_notice: format!(
                    "Subtopic \"{topic}\" already covered by ancestor {}. \
                     Synthesize against its result instead of re-spawning.",
                    ancestor.id
                ),
            });
        }
        s.fingerprints.insert(fingerprint.clone());
        Ok(fingerprint)
    }

    /// `register`: record a spawned node (after a successful check).
    pub fn register(&self, node: GraphNode) {
        let mut s = self.lock();
        if !node.brief_hash.is_empty() {
            s.fingerprints.insert(node.brief_hash.clone());
        }
        s.nodes.insert(node.id.clone(), node);
    }

    /// `releaseFingerprint`: drop a reservation; a no-op while a registered
    /// node owns the fingerprint.
    pub fn release_fingerprint(&self, fingerprint: &str) {
        let mut s = self.lock();
        if s.owner_of(fingerprint).is_none() {
            s.fingerprints.remove(fingerprint);
        }
    }

    /// `unregisterFingerprint`: free a node's brief (its run failed or was
    /// cancelled) so a corrected retry is not refused as a duplicate.
    ///
    /// Deviation (fix): the node also gives up ownership of the hash. Node
    /// keeps it, so a later retry of the same brief that is refused before it
    /// registers (fan-out, budget) cannot release its reservation — the failed
    /// node still "owns" it — and every further retry is refused as handled
    /// by the failed node.
    pub fn unregister_fingerprint(&self, node_id: &str) {
        let mut s = self.lock();
        let hash = s
            .nodes
            .get_mut(node_id)
            .map(|n| std::mem::take(&mut n.brief_hash))
            .filter(|h| !h.is_empty());
        if let Some(h) = hash {
            s.fingerprints.remove(&h);
        }
    }

    #[must_use]
    pub fn get(&self, node_id: &str) -> Option<GraphNode> {
        self.lock().nodes.get(node_id).cloned()
    }

    /// `walkAncestors`: parent, grandparent, … (not the node itself).
    #[must_use]
    pub fn ancestors(&self, node_id: &str) -> Vec<GraphNode> {
        let s = self.lock();
        walk_ancestors(&s, node_id).cloned().collect()
    }

    #[must_use]
    pub fn has_escalated(&self, node_id: &str) -> bool {
        self.lock()
            .nodes
            .get(node_id)
            .is_some_and(|n| n.escalation_used)
    }

    /// `markEscalated`: false when the node is unknown or already escalated.
    pub fn mark_escalated(&self, node_id: &str) -> bool {
        match self.lock().nodes.get_mut(node_id) {
            Some(n) if !n.escalation_used => {
                n.escalation_used = true;
                true
            }
            _ => false,
        }
    }

    /// `(nodeCount, fingerprintCount)` of `snapshot()`.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        let s = self.lock();
        (s.nodes.len(), s.fingerprints.len())
    }
}

fn walk_ancestors<'s>(s: &'s State, start: &str) -> impl Iterator<Item = &'s GraphNode> {
    let mut cur = s.nodes.get(start);
    std::iter::from_fn(move || {
        let parent = s.nodes.get(cur?.parent_node_id.as_deref()?)?;
        cur = Some(parent);
        Some(parent)
    })
}

/// The per-root-session registry (`getCallGraph` / `peekCallGraph`).
#[derive(Debug, Default)]
pub struct CallGraphs(Mutex<HashMap<String, Arc<CallGraph>>>);

impl CallGraphs {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<CallGraph>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The graph of `root_session_id`, created on first use.
    #[must_use]
    pub fn get(&self, root_session_id: &str) -> Arc<CallGraph> {
        Arc::clone(
            self.lock()
                .entry(root_session_id.to_owned())
                .or_insert_with(|| Arc::new(CallGraph::new(root_session_id))),
        )
    }

    #[must_use]
    pub fn peek(&self, root_session_id: &str) -> Option<Arc<CallGraph>> {
        self.lock().get(root_session_id).cloned()
    }

    /// Drop the graph of one session; safe to repeat.
    /// A holder of the old `Arc` sees it empty, as Node's `clear()`.
    pub fn release(&self, root_session_id: &str) {
        if let Some(g) = self.lock().remove(root_session_id) {
            *g.lock() = State::default();
        }
    }

    /// Drop the graphs of all sessions but those `in_use`, which is asked while
    /// no graph can be added.
    pub fn release_unused(&self, in_use: impl FnOnce() -> HashSet<String>) {
        let mut graphs = self.lock();
        let in_use = in_use();
        graphs.retain(|session, _| in_use.contains(session));
    }
}
