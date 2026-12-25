//! Pipeline execution graph and token budget, the pure parts of the pipeline
//! manager: `src/core/agent/pipeline-graph.ts` (compile a template into
//! nodes and edges, validate, pick the next edge) and
//! `src/core/agent/pipeline-budget.ts`. No database, no workers.

use std::collections::{HashMap, HashSet, VecDeque};

/// The template fields the compiler reads (`StageTemplate`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stage {
    pub name: String,
    /// `stageType`; `qa_validation` and `human_input` change the graph.
    pub stage_type: Option<String>,
    pub max_retries: Option<u32>,
    pub retry_target_stage: Option<i64>,
    pub loop_over_plan: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Step,
    Foreach,
    Human,
}

impl NodeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::Foreach => "foreach",
            Self::Human => "human",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeCondition {
    Always,
    QaPass,
    QaFail,
    AuditGateFailed,
    LoopBody,
    LoopDone,
    OnError,
}

impl EdgeCondition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::QaPass => "qa_pass",
            Self::QaFail => "qa_fail",
            Self::AuditGateFailed => "audit_gate_failed",
            Self::LoopBody => "loop_body",
            Self::LoopDone => "loop_done",
            Self::OnError => "on_error",
        }
    }
}

/// What a node reported; drives edge selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeOutcome {
    Ok,
    QaPass,
    QaFail,
    AuditGateFailed,
    LoopNext,
    LoopDone,
    Error,
}

impl NodeOutcome {
    /// Conditions this outcome follows, in preference order (`MATCHES`).
    const fn matches(self) -> &'static [EdgeCondition] {
        use EdgeCondition as C;
        match self {
            Self::Ok => &[C::Always],
            Self::QaPass => &[C::QaPass, C::Always],
            Self::QaFail => &[C::QaFail],
            Self::AuditGateFailed => &[C::AuditGateFailed],
            Self::LoopNext => &[C::LoopBody],
            Self::LoopDone => &[C::LoopDone, C::Always],
            Self::Error => &[C::OnError],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNode {
    pub key: String,
    pub kind: NodeKind,
    pub name: String,
    /// Index into the template's stages; -1 for a synthesized `foreach` head.
    pub template_index: i64,
    /// The `foreach` head owning a loop body node.
    pub parent_key: Option<String>,
    pub ordinal: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub condition: EdgeCondition,
    /// Required on every backward edge outside a plan loop.
    pub max_traversals: Option<u32>,
    pub ordinal: usize,
}

impl GraphEdge {
    /// `edgeId`: the triple the DB row is keyed on.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}->{}:{}", self.from, self.to, self.condition.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineGraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Empty for an empty template.
    pub entry_key: String,
}

/// `nodeKeyFor`.
#[must_use]
pub fn node_key_for(template_index: usize) -> String {
    format!("n{template_index}")
}

enum Segment {
    Step(usize),
    Loop { key: String, indices: Vec<usize> },
}

impl Segment {
    fn head(&self) -> String {
        match self {
            Self::Step(i) => node_key_for(*i),
            Self::Loop { key, .. } => key.clone(),
        }
    }
}

fn index_i64(i: usize) -> i64 {
    i64::try_from(i).unwrap_or(i64::MAX)
}

/// `compileTemplateToGraph`: a chain of steps; a `qa_validation` step gets
/// `qa_pass` forward, a bounded `qa_fail` back to its retry target and a
/// bounded `audit_gate_failed` to itself; each maximal run of `loopOverPlan`
/// steps becomes the body of one synthesized `foreach` node.
#[must_use]
pub fn compile_template_to_graph(stages: &[Stage]) -> PipelineGraph {
    let mut segments = Vec::new();
    let mut i = 0;
    while i < stages.len() {
        if !stages[i].loop_over_plan {
            segments.push(Segment::Step(i));
            i += 1;
            continue;
        }
        let start = i;
        let mut indices = Vec::new();
        while i < stages.len() && stages[i].loop_over_plan {
            indices.push(i);
            i += 1;
        }
        segments.push(Segment::Loop {
            key: format!("loop{start}"),
            indices,
        });
    }

    let mut nodes = Vec::new();
    let push_step = |nodes: &mut Vec<GraphNode>, index: usize, parent_key: Option<&str>| {
        let ordinal = nodes.len();
        nodes.push(GraphNode {
            key: node_key_for(index),
            kind: if stages[index].stage_type.as_deref() == Some("human_input") {
                NodeKind::Human
            } else {
                NodeKind::Step
            },
            name: stages[index].name.clone(),
            template_index: index_i64(index),
            parent_key: parent_key.map(str::to_owned),
            ordinal,
        });
    };
    for seg in &segments {
        match seg {
            Segment::Step(index) => push_step(&mut nodes, *index, None),
            Segment::Loop { key, indices } => {
                let ordinal = nodes.len();
                nodes.push(GraphNode {
                    key: key.clone(),
                    kind: NodeKind::Foreach,
                    name: "For each plan item".to_owned(),
                    template_index: -1,
                    parent_key: None,
                    ordinal,
                });
                for &index in indices {
                    push_step(&mut nodes, index, Some(key));
                }
            }
        }
    }

    let mut edges = Vec::new();
    for (s, seg) in segments.iter().enumerate() {
        let exit_to = segments.get(s + 1).map(Segment::head);
        match seg {
            Segment::Loop { key, indices } => {
                edges.push(GraphEdge {
                    from: key.clone(),
                    to: node_key_for(indices[0]),
                    condition: EdgeCondition::LoopBody,
                    max_traversals: None,
                    ordinal: 0,
                });
                if let Some(to) = exit_to {
                    edges.push(GraphEdge {
                        from: key.clone(),
                        to,
                        condition: EdgeCondition::LoopDone,
                        max_traversals: None,
                        ordinal: 1,
                    });
                }
                // The last body node returns to the head for the next item;
                // the plan bounds that cycle, not a counter.
                for (b, &index) in indices.iter().enumerate() {
                    let forward = indices
                        .get(b + 1)
                        .map_or_else(|| key.clone(), |&next| node_key_for(next));
                    push_stage_edges(&mut edges, stages, index, Some(forward), Some(indices));
                }
            }
            Segment::Step(index) => push_stage_edges(&mut edges, stages, *index, exit_to, None),
        }
    }
    PipelineGraph {
        nodes,
        edges,
        entry_key: segments.first().map(Segment::head).unwrap_or_default(),
    }
}

fn push_stage_edges(
    edges: &mut Vec<GraphEdge>,
    stages: &[Stage],
    index: usize,
    forward_to: Option<String>,
    loop_indices: Option<&[usize]>,
) {
    let stage = &stages[index];
    let from = node_key_for(index);
    if stage.stage_type.as_deref() != Some("qa_validation") {
        if let Some(to) = forward_to {
            edges.push(GraphEdge {
                from,
                to,
                condition: EdgeCondition::Always,
                max_traversals: None,
                ordinal: 0,
            });
        }
        return;
    }
    // The explicit target wins; else the previous step in a chain, the first
    // body node in a loop. A loop's target must stay inside its body.
    let mut target = stage
        .retry_target_stage
        .unwrap_or_else(|| loop_indices.map_or(index_i64(index) - 1, |l| index_i64(l[0])));
    if let Some(l) = loop_indices
        && !l.iter().any(|&i| index_i64(i) == target)
    {
        target = index_i64(l[0]);
    }
    if target < 0 {
        target = index_i64(index);
    }
    let bound = Some(stage.max_retries.unwrap_or(3));
    if let Some(to) = forward_to {
        edges.push(GraphEdge {
            from: from.clone(),
            to,
            condition: EdgeCondition::QaPass,
            max_traversals: None,
            ordinal: 0,
        });
    }
    edges.push(GraphEdge {
        from: from.clone(),
        to: format!("n{target}"),
        condition: EdgeCondition::QaFail,
        max_traversals: bound,
        ordinal: 1,
    });
    edges.push(GraphEdge {
        to: from.clone(),
        from,
        condition: EdgeCondition::AuditGateFailed,
        max_traversals: bound,
        ordinal: 2,
    });
}

/// `validateGraph`: structural defects, each an infinite loop or a stranded
/// node at run time. Empty when the graph is sound.
#[must_use]
pub fn validate_graph(graph: &PipelineGraph) -> Vec<String> {
    if graph.nodes.is_empty() {
        return vec!["graph has no nodes".to_owned()];
    }
    let mut errors = Vec::new();
    let keys: HashSet<&str> = graph.nodes.iter().map(|n| n.key.as_str()).collect();
    if !keys.contains(graph.entry_key.as_str()) {
        errors.push(format!("entry node '{}' does not exist", graph.entry_key));
    }
    if keys.len() != graph.nodes.len() {
        errors.push("duplicate node keys".to_owned());
    }
    for e in &graph.edges {
        if !keys.contains(e.from.as_str()) {
            errors.push(format!("edge from unknown node '{}'", e.from));
        }
        if !keys.contains(e.to.as_str()) {
            errors.push(format!("edge to unknown node '{}'", e.to));
        }
    }
    let mut reachable = HashSet::from([graph.entry_key.as_str()]);
    let mut queue = VecDeque::from([graph.entry_key.as_str()]);
    while let Some(cur) = queue.pop_front() {
        for e in graph.edges.iter().filter(|e| e.from == cur) {
            if reachable.insert(e.to.as_str()) {
                queue.push_back(e.to.as_str());
            }
        }
    }
    for n in &graph.nodes {
        if !reachable.contains(n.key.as_str()) {
            errors.push(format!("node '{}' is unreachable from the entry", n.key));
        }
    }
    // A `foreach` head bounds its own cycle; any other backward edge needs a bound.
    // Later nodes win on a duplicate key, as in Node's `new Map(...)`.
    let ordinal: HashMap<&str, usize> = graph
        .nodes
        .iter()
        .map(|n| (n.key.as_str(), n.ordinal))
        .collect();
    let ord = |k: &str| ordinal.get(k).copied().unwrap_or(0);
    for e in &graph.edges {
        let foreach_target = graph
            .nodes
            .iter()
            .any(|n| n.kind == NodeKind::Foreach && n.key == e.to);
        if ord(&e.to) <= ord(&e.from) && !foreach_target && e.max_traversals.is_none() {
            errors.push(format!(
                "backward edge '{}' -> '{}' has no maxTraversals (unbounded cycle)",
                e.from, e.to
            ));
        }
    }
    errors
}

/// Live traversal count per edge id.
pub type Traversals = HashMap<String, u32>;

fn used(traversals: &Traversals, e: &GraphEdge) -> u32 {
    traversals.get(&e.id()).copied().unwrap_or(0)
}

/// `selectEdge`: the edge to follow, or `None` (the walk ends here). An edge
/// at its bound is skipped, so an exhausted retry falls through.
#[must_use]
pub fn select_edge<'g>(
    graph: &'g PipelineGraph,
    from: &str,
    outcome: NodeOutcome,
    traversals: &Traversals,
) -> Option<&'g GraphEdge> {
    let mut candidates: Vec<&GraphEdge> = graph.edges.iter().filter(|e| e.from == from).collect();
    candidates.sort_by_key(|e| e.ordinal);
    outcome.matches().iter().find_map(|&condition| {
        candidates.iter().copied().find(|e| {
            e.condition == condition && e.max_traversals.is_none_or(|max| used(traversals, e) < max)
        })
    })
}

/// `routeExhausted`: a route for this outcome existed and every matching
/// edge is at its bound (as opposed to no route at all).
#[must_use]
pub fn route_exhausted(
    graph: &PipelineGraph,
    from: &str,
    outcome: NodeOutcome,
    traversals: &Traversals,
) -> bool {
    let conditions = outcome.matches();
    let mut candidates = graph
        .edges
        .iter()
        .filter(|e| e.from == from && conditions.contains(&e.condition))
        .peekable();
    candidates.peek().is_some()
        && candidates.all(|e| {
            e.max_traversals
                .is_some_and(|max| used(traversals, e) >= max)
        })
}

/// `isRetryExhausted`: the node's `qa_fail` edge exists and is used up.
#[must_use]
pub fn is_retry_exhausted(graph: &PipelineGraph, from: &str, traversals: &Traversals) -> bool {
    graph
        .edges
        .iter()
        .find(|e| e.from == from && e.condition == EdgeCondition::QaFail)
        .and_then(|e| e.max_traversals.map(|max| used(traversals, e) >= max))
        .unwrap_or(false)
}

/// A plan item as the budget reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetItem {
    pub id: String,
    pub status: String,
}

/// `pipelineBudget`'s answer.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineBudget {
    pub pool: f64,
    pub spent: f64,
    /// `None` when there is no pool.
    pub percent: Option<f64>,
    pub remaining_items: usize,
    /// `None` until an item of this run completed with a recorded spend.
    pub projected_remaining_tokens: Option<f64>,
    pub projection_exceeds_pool: bool,
    pub projection_basis: String,
    pub exhausted: bool,
    pub warning: bool,
}

/// `pipelineBudget`. `token_budget` is `metadata.tokenBudget` when it is a
/// number; `tokens_by_item` is `metadata.tokensByItem`; `node_tokens` the
/// pipeline nodes' `tokensUsed`. The projection is the average spend of
/// completed items times the items still open.
#[must_use]
#[allow(clippy::cast_precision_loss, clippy::implicit_hasher)]
pub fn pipeline_budget(
    token_budget: Option<f64>,
    default_pool: f64,
    node_tokens: &[Option<f64>],
    items: &[BudgetItem],
    tokens_by_item: &HashMap<String, f64>,
) -> PipelineBudget {
    let pool = token_budget.unwrap_or(default_pool);
    let spent: f64 = node_tokens.iter().map(|t| t.unwrap_or(0.0)).sum();
    let completed: Vec<f64> = items
        .iter()
        .filter(|i| i.status == "done")
        .filter_map(|i| tokens_by_item.get(&i.id).copied())
        .collect();
    let remaining = items
        .iter()
        .filter(|i| i.status != "done" && i.status != "skipped")
        .count();
    let projected = (!completed.is_empty()).then(|| {
        let average = completed.iter().sum::<f64>() / completed.len() as f64;
        (average * remaining as f64).ceil()
    });
    PipelineBudget {
        projection_exceeds_pool: pool > 0.0 && projected.is_some_and(|p| spent + p > pool),
        pool,
        spent,
        percent: (pool > 0.0).then_some(spent / pool * 100.0),
        remaining_items: remaining,
        projected_remaining_tokens: projected,
        projection_basis: if completed.is_empty() {
            "Insufficient completed-item evidence".to_owned()
        } else {
            format!("{} completed items in this run", completed.len())
        },
        exhausted: pool > 0.0 && spent >= pool,
        warning: pool > 0.0 && spent >= pool * 0.8,
    }
}
