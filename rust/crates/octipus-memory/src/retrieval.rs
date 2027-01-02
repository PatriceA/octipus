//! Turn-start retrieval (src/core/memory/retrieval.ts): the memories put in
//! front of the model this turn, and the block they are rendered into.
//!
//! While the corpus fits the token budget, the block is the standing
//! ordering (`retrieve_top`) alone. Once it does not, and the turn has text,
//! the rows nearest the turn (`retrieve_relevant`) are interleaved with it,
//! so neither ordering can fill the block on its own. Only the rows the
//! relevance pass found count as accessed.

use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;

use octipus_models::estimate_tokens;
use sqlx::PgPool;

use crate::repository::{
    MemoryAccessScope, MemoryRecord, record_access, retrieve_relevant, retrieve_top,
};
use crate::text::{is_js_space, js_to_fixed2};

/// `DEFAULT_MEMORY_TOKEN_BUDGET`.
pub const DEFAULT_MEMORY_TOKEN_BUDGET: usize = 250;
/// `RELEVANT_CANDIDATE_LIMIT`: the most rows relevance can claim.
pub const RELEVANT_CANDIDATE_LIMIT: i64 = 8;

const HEADER: &str = "\n\nKnown about the user (long-term memory):\n";

/// `MemoryContextScope`.
#[derive(Debug, Clone, Default)]
pub struct MemoryContextScope {
    pub access: MemoryAccessScope,
    /// Rows per ordering (default 20).
    pub limit: Option<i64>,
    /// What the turn is about; ranks against it once the corpus overflows.
    pub query: Option<String>,
    /// The budget the caller renders with (default 250).
    pub token_budget: Option<usize>,
}

fn render_line(m: &MemoryRecord) -> String {
    let conf = m.confidence.0;
    if conf < 0.9 {
        format!(
            "- ({}, p≈{}) {}",
            m.fact_type,
            js_to_fixed2(conf),
            m.content
        )
    } else {
        format!("- ({}) {}", m.fact_type, m.content)
    }
}

struct Fit {
    lines: Vec<String>,
    used: usize,
    dropped: usize,
}

/// `fitToBudget`: keep each row that still fits, skipping (not stopping at)
/// one too large for what is left.
fn fit_to_budget(rows: &[MemoryRecord], budget: usize) -> Fit {
    let mut fit = Fit {
        lines: Vec::new(),
        used: estimate_tokens(HEADER),
        dropped: 0,
    };
    for m in rows {
        let line = render_line(m);
        let cost = estimate_tokens(&line) + 1;
        if fit.used + cost > budget {
            fit.dropped += 1;
            continue;
        }
        fit.lines.push(line);
        fit.used += cost;
    }
    fit
}

/// `interleave`: `a[0], b[0], a[1], b[1], …`, each row once, up to `limit`.
fn interleave(a: &[MemoryRecord], b: &[MemoryRecord], limit: usize) -> Vec<MemoryRecord> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        if out.len() >= limit {
            break;
        }
        for row in [a.get(i), b.get(i)].into_iter().flatten() {
            if out.len() >= limit || !seen.insert(row.id.clone()) {
                continue;
            }
            out.push(row.clone());
        }
    }
    out
}

fn first(rows: &[MemoryRecord], limit: usize) -> Vec<MemoryRecord> {
    rows.iter().take(limit).cloned().collect()
}

/// `retrieveForContext`. `embed` is the query embedder, `None` when the
/// `embedding` capability is off; it is called only when ranking runs. An
/// embedding or relevance failure costs the turn its ranking, never its
/// memory (logged at debug, as in Node).
///
/// # Errors
/// The standing query failed.
pub async fn retrieve_for_context<F, Fut, E>(
    db: &PgPool,
    scope: &MemoryContextScope,
    embed: Option<F>,
) -> Result<Vec<MemoryRecord>, crate::Error>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Vec<f64>, E>>,
    E: Display,
{
    let limit = scope.limit.unwrap_or(20);
    let take = usize::try_from(limit).unwrap_or(0);
    let budget = scope.token_budget.unwrap_or(DEFAULT_MEMORY_TOKEN_BUDGET);

    // One row past the limit, so "the corpus fits" is a fact.
    let standing = retrieve_top(db, &scope.access, Some(limit + 1)).await?;
    let overflows = standing.len() > take || fit_to_budget(&standing, budget).dropped > 0;
    let query = scope
        .query
        .as_deref()
        .filter(|q| !q.chars().all(is_js_space));
    let (Some(query), true) = (query, overflows) else {
        return Ok(first(&standing, take));
    };
    let relevant = if let Some(embed) = embed {
        match embed(query.to_owned()).await {
            Ok(vector) => {
                match retrieve_relevant(
                    db,
                    &vector,
                    &scope.access,
                    Some(RELEVANT_CANDIDATE_LIMIT.min(limit)),
                )
                .await
                {
                    Ok(rows) => rows.into_iter().map(|r| r.row).collect(),
                    Err(err) => {
                        tracing::debug!(%err, "memory relevance ranking skipped — falling back to access + recency");
                        Vec::new()
                    }
                }
            }
            Err(err) => {
                tracing::debug!(%err, "memory relevance ranking skipped — falling back to access + recency");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let lexical = crate::repository::matching_text(
        db,
        &scope.access,
        query,
        !relevant.is_empty(),
        RELEVANT_CANDIDATE_LIMIT.min(limit),
    )
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err,"Keyword ranking failed; retaining standing and vector matches");
        Vec::new()
    });
    let relevant = interleave(&lexical, &relevant, take);
    if relevant.is_empty() {
        return Ok(first(&standing, take));
    }
    let rows = interleave(&relevant, &first(&standing, take), take);
    // Count the rows the turn reached for, not those along for the ride.
    let reached: HashSet<&str> = relevant.iter().map(|r| r.id.as_str()).collect();
    record_access(
        db,
        rows.iter()
            .filter(|r| reached.contains(r.id.as_str()))
            .map(|r| r.id.clone())
            .collect(),
    );
    Ok(rows)
}

/// `renderMemoriesBlock`: the rows that fit `token_budget` as a system-prompt
/// block; empty when nothing fits. Hedged facts (< 0.9) show their confidence.
#[must_use]
pub fn render_memories_block(rows: &[MemoryRecord], token_budget: usize) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let fit = fit_to_budget(rows, token_budget);
    if fit.dropped > 0 {
        tracing::debug!(
            rendered = fit.lines.len(),
            dropped = fit.dropped,
            token_budget,
            used_tokens = fit.used,
            "memory block trimmed to token budget"
        );
    }
    if fit.lines.is_empty() {
        return String::new();
    }
    format!("{HEADER}{}\n", fit.lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::Confidence;

    fn row(id: &str) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            user_id: String::new(),
            workspace_id: None,
            agent_scope: None,
            fact_type: "profile".into(),
            content: format!("fact {id}"),
            embedding_version: String::new(),
            source_message_id: None,
            source_quote: None,
            kind: None,
            status: None,
            expires_at: None,
            archive_reason: None,
            confidence: Confidence(1.0),
            valid_until: None,
            superseded_by: None,
            access_count: 0,
            last_accessed_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn interleave_alternates_dedupes_and_caps() {
        let a = [row("r1"), row("s1"), row("r3")];
        let b = [row("s1"), row("s2")];
        let ids: Vec<String> = interleave(&a, &b, 4).into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["r1", "s1", "s2", "r3"]);
        assert_eq!(interleave(&a, &b, 1).len(), 1);
    }

    #[test]
    fn block_renders_hedged_confidence_and_skips_oversized_rows() {
        let mut hedged = row("h");
        hedged.confidence = Confidence(0.625);
        let mut big = row("big");
        big.content = "word ".repeat(400);
        let block = render_memories_block(&[big, hedged, row("x")], 60);
        assert_eq!(
            block,
            "\n\nKnown about the user (long-term memory):\n- (profile, p≈0.63) fact h\n- (profile) fact x\n"
        );
        assert_eq!(render_memories_block(&[], 60), "");
    }
}
