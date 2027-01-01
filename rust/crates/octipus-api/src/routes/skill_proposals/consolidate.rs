//! `POST /api/skills/proposals/consolidate` (src/api/routes/skill-proposals.ts):
//! `consolidateProposals(user.id)` (src/core/learning/consolidation.ts) with
//! `ensureSkillEmbeddings` / `ensureProposalEmbeddings`
//! (src/skills/embedding-backfill.ts) and the lesson-note merge helpers of
//! src/core/learning/lesson-notes.ts.
//!
//! The caller's own proposals and lesson notes only, admins included. The
//! daily maintenance run over every user is not started here.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use octipus_models::content::Content;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};

use super::merge::{
    Absorbed, Call, ModelReply, Promote, ROW_SQL, Row, RowTuple, absorb, call_merge_model,
    is_recurring, learning, promote_if_eligible, read_json, row,
};
use crate::AppState;
use crate::note_embed::note_content;
use crate::pipeline::{Failure, Principal, Reply, js_trim};
use crate::routes::notes::{OWNER, ROW_JSON};
use crate::routes::notes_write::{SaveInput, Scope, save};

/// `MAX_PROPOSAL_MERGE_CALLS`.
const MAX_PROPOSAL_MERGE_CALLS: usize = 20;
/// `MAX_LESSON_MERGE_CALLS`.
const MAX_LESSON_MERGE_CALLS: usize = 20;
/// `ConsolidationOptions.maxMerges`' default.
const MAX_MERGES: usize = 20;
/// `MAX_LESSON_REFS`.
const MAX_LESSON_REFS: usize = 50;
/// `MAX_LESSON_CHARS`.
const MAX_LESSON_CHARS: usize = 4000;
/// `LESSON_TAG`.
const LESSON_TAG: &str = "session-learning";
/// `LESSON_KINDS`.
const LESSON_KINDS: [&str; 3] = ["decision", "constraint", "fact"];

const LESSON_PROMPT: &str = r#"You maintain lesson notes: what is true about a project, or what was decided and why. EXISTING is a lesson note; INCOMING is a new observation that may be the same lesson.
Reply with ONLY a JSON object: {"verdict": "merged" | "unchanged" | "distinct", "title": string, "content": string}.
- "merged": INCOMING adds to, corrects or updates EXISTING. Return the combined note: "title" a short name of the lesson, "content" the lesson in markdown. Keep what in EXISTING is still true, prefer INCOMING where they conflict, keep the alternative a decision rejected, drop session details (ids, dates, people, secrets). At most 4000 characters.
- "unchanged": INCOMING adds nothing new. "title" and "content" are "".
- "distinct": INCOMING is a different lesson. Only when "allowDistinct" is true; otherwise choose "merged" or "unchanged"."#;

/// `ConsolidationReport`.
#[derive(Default)]
pub(crate) struct Report {
    pub(crate) merged: usize,
    pub(crate) expired: usize,
    pub(crate) promoted: usize,
    pub(crate) embedded: usize,
    pub(crate) degraded: usize,
    pub(crate) notes_merged: usize,
    pub(crate) notes_archived: usize,
}

/// `POST /api/skills/proposals/consolidate`.
pub(crate) async fn consolidate_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref().map(|u| u.id.clone()) else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "authentication required" }),
        ));
    };
    match consolidate(&state, &user).await {
        Ok(r) => Ok(Reply::ok(json!({
            "merged": r.merged, "expired": r.expired, "promoted": r.promoted, "embedded": r.embedded,
            "degraded": r.degraded, "notesMerged": r.notes_merged, "notesArchived": r.notes_archived,
        }))),
        Err(err) => {
            tracing::error!(%err, user_id = %user, "Skill proposal consolidation failed");
            Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            ))
        }
    }
}

/// `consolidateProposals(userId)`.
#[allow(clippy::too_many_lines)] // Node's six steps, in order
pub(crate) async fn consolidate(state: &Arc<AppState>, user: &str) -> Result<Report, Failure> {
    let db = state.db()?;
    let duplicate = learning(state, "duplicateSimilarity", 0.85).await;
    let related = learning(state, "relatedSimilarity", 0.70).await;
    let ttl_days = learning(state, "candidateTtlDays", 30.0).await;
    let recurrence = learning(state, "recurrenceSessions", 2.0).await;
    // 1. Embeddings.
    let mut report = Report {
        embedded: ensure_skill_embeddings(db).await? + ensure_proposal_embeddings(db, user).await?,
        ..Report::default()
    };

    // 2. Greedy clustering, pairs re-read after every round that merged.
    let mut distinct: HashSet<(String, String)> = HashSet::new();
    let threshold = related.min(duplicate);
    let mut calls = 0;
    let mut merged_this_round = true;
    while merged_this_round && report.merged < MAX_MERGES && calls < MAX_PROPOSAL_MERGE_CALLS {
        merged_this_round = false;
        let mut pairs: Vec<(String, String, f64)> = sqlx::query_as(
            "SELECT a.id::text, b.id::text, 1 - (a.embedding <=> b.embedding) AS similarity
               FROM skill_proposals a
               JOIN skill_proposals b ON b.user_id = a.user_id AND a.id < b.id
                    AND a.workspace_id IS NOT DISTINCT FROM b.workspace_id
              WHERE a.user_id = $1::uuid
                AND a.status IN ('pending', 'candidate') AND b.status IN ('pending', 'candidate')
                AND a.kind <> 'patch' AND b.kind <> 'patch'
                AND a.embedding IS NOT NULL AND b.embedding IS NOT NULL
                AND vector_dims(a.embedding) = vector_dims(b.embedding)
                AND 1 - (a.embedding <=> b.embedding) >= $2
              ORDER BY similarity DESC, a.id, b.id",
        )
        .bind(user)
        .bind(threshold)
        .fetch_all(db)
        .await?;
        pairs.retain(|p| !distinct.contains(&(p.0.clone(), p.1.clone())));
        if pairs.is_empty() {
            break;
        }
        let ids: Vec<&str> = pairs
            .iter()
            .flat_map(|p| [p.0.as_str(), p.1.as_str()])
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let rows: HashMap<String, (Row, String)> = load_proposals(db, user, &ids).await?;
        let best = |a: &str, b: &str| -> Option<&(Row, String)> {
            match (rows.get(a), rows.get(b)) {
                (Some(x), Some(y)) => Some(if better_target(x, y) { x } else { y }),
                (x, y) => x.or(y),
            }
        };
        pairs.sort_by(|p, q| {
            match (best(&p.0, &p.1), best(&q.0, &q.1)) {
                (Some(bp), Some(bq)) if bp.0.id != bq.0.id => {
                    if better_target(bp, bq) {
                        return std::cmp::Ordering::Less;
                    }
                    return std::cmp::Ordering::Greater;
                }
                _ => {}
            }
            q.2.total_cmp(&p.2)
        });
        let mut touched: HashSet<String> = HashSet::new();
        for (a, b, similarity) in &pairs {
            if report.merged >= MAX_MERGES || calls >= MAX_PROPOSAL_MERGE_CALLS {
                break;
            }
            if touched.contains(a) || touched.contains(b) {
                continue;
            }
            let (Some(x), Some(y)) = (rows.get(a), rows.get(b)) else {
                continue;
            };
            let (target, absorbed) = if better_target(x, y) { (x, y) } else { (y, x) };
            let allow_distinct = *similarity < duplicate;
            let outcome = absorb(state, db, &absorbed.0, &target.0, allow_distinct).await?;
            calls += usize::from(!matches!(outcome, Absorbed::Refused(_)));
            match outcome {
                // Left as they are; the other pairs go on.
                Absorbed::Distinct | Absorbed::Refused(_) => {
                    distinct.insert((a.clone(), b.clone()));
                }
                Absorbed::NotOpen(_) => {
                    touched.insert(a.clone());
                    touched.insert(b.clone());
                }
                Absorbed::Merged(m) => {
                    touched.insert(a.clone());
                    touched.insert(b.clone());
                    report.merged += 1;
                    report.degraded += usize::from(m.degraded);
                    report.promoted += usize::from(m.promoted);
                    merged_this_round = true;
                }
            }
        }
    }

    // 3. Expiry: candidates not seen again in time, with the rows merged into
    // them; one that already recurred only waits for a cap and is kept.
    let mut tx = db.begin().await?;
    let aged: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, source_refs::text, signal FROM skill_proposals
          WHERE user_id = $1::uuid AND status = 'candidate'
            AND last_exemplar_at < now() - $2::float8 * interval '1 day' FOR UPDATE",
    )
    .bind(user)
    .bind(ttl_days)
    .fetch_all(&mut *tx)
    .await?;
    let expired: Vec<String> = aged
        .into_iter()
        .filter(|(_, refs, signal)| {
            let refs: Value = serde_json::from_str(refs).unwrap_or_else(|_| json!([]));
            !is_recurring(&refs, signal.as_deref(), recurrence)
        })
        .map(|r| r.0)
        .collect();
    if !expired.is_empty() {
        sqlx::query(
            "DELETE FROM skill_proposals WHERE user_id = $1::uuid
               AND ((id::text = ANY($2) AND status = 'candidate') OR (merged_into_id::text = ANY($2) AND status = 'merged'))",
        )
        .bind(user)
        .bind(&expired)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    report.expired = expired.len();

    // 4. Promotion, oldest first, until a cap is reached.
    let candidates: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM skill_proposals WHERE user_id = $1::uuid AND status = 'candidate' AND kind <> 'patch'
          ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    for id in candidates {
        match promote_if_eligible(state, db, &id).await? {
            Promote::Promoted => report.promoted += 1,
            Promote::Not("max_pending" | "per_day") => break,
            Promote::Not(_) => {}
        }
    }

    // 5. and 6. Lesson notes.
    report.notes_merged = consolidate_lessons(
        state,
        db,
        user,
        (duplicate, related),
        MAX_MERGES.saturating_sub(report.merged),
    )
    .await?;
    report.notes_archived = expire_lessons(state, db, user).await?;
    tracing::info!(
        user_id = user,
        merged = report.merged,
        expired = report.expired,
        promoted = report.promoted,
        embedded = report.embedded,
        degraded = report.degraded,
        notes_merged = report.notes_merged,
        notes_archived = report.notes_archived,
        "Skill proposals and lesson notes consolidated"
    );
    Ok(report)
}

/// The caller's proposals among `ids`, each with its `created_at`.
async fn load_proposals(
    db: &PgPool,
    user: &str,
    ids: &[&str],
) -> Result<HashMap<String, (Row, String)>, sqlx::Error> {
    let found: Vec<RowTuple> = sqlx::query_as(AssertSqlSafe(format!(
        "{ROW_SQL} WHERE id::text = ANY($1) AND user_id = $2::uuid"
    )))
    .bind(ids)
    .bind(user)
    .fetch_all(db)
    .await?;
    let created: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT id::text, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') FROM skill_proposals
          WHERE id::text = ANY($1) AND user_id = $2::uuid",
    )
    .bind(ids)
    .bind(user)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    Ok(found
        .into_iter()
        .map(row)
        .map(|r| {
            let at = created.get(&r.id).cloned().unwrap_or_default();
            (r.id.clone(), (r, at))
        })
        .collect())
}

/// `betterTarget`: a pending row before a candidate, then more observations
/// (both pending), then the older, ids breaking a tie.
fn better_target(p: &(Row, String), q: &(Row, String)) -> bool {
    let (pending_p, pending_q) = (p.0.status == "pending", q.0.status == "pending");
    if pending_p != pending_q {
        return pending_p;
    }
    if pending_p && p.0.exemplar_count != q.0.exemplar_count {
        return p.0.exemplar_count > q.0.exemplar_count;
    }
    if p.1 == q.1 {
        p.0.id < q.0.id
    } else {
        p.1 < q.1
    }
}

// ── embeddings ────────────────────────────────────────────────────────

/// `embedRows`: the first row alone, so a missing model stops after one
/// attempt; a failing row is logged and the rest go on. Embedded count.
// ponytail: one row at a time where Node embeds batches of 20 concurrently;
// batch it if a large backfill gets slow.
async fn embed_rows<F, Fut>(
    rows: Vec<(String, String, String, Content)>,
    component: &str,
    store: F,
) -> Result<usize, Failure>
where
    F: Fn(String, String, String, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), sqlx::Error>>,
{
    let mut embedded = 0;
    let mut refused: Vec<String> = Vec::new();
    for (i, (id, name, description, carries)) in rows.into_iter().enumerate() {
        match crate::note_embed::embed_document(&format!("{name}\n{description}"), carries.clone())
            .await
        {
            Ok(v) => {
                store(id, name, description, json!(v).to_string()).await?;
                embedded += 1;
            }
            Err(err) if i == 0 && err == octipus_models::embed::NO_EMBEDDING_MODEL => {
                tracing::warn!(
                    component,
                    "No embedding model configured: skill and proposal embeddings are not computed, dedup compares names only. Assign a model to the embedding topic on the Models page."
                );
                return Ok(0);
            }
            Err(err) => match crate::note_embed::refused(&carries).await {
                Some(why) => refused.push(why),
                None => {
                    tracing::error!(%err, id, name, component, "Embedding backfill: row failed (continuing)");
                }
            },
        }
    }
    if let Some(why) = refused.first() {
        tracing::info!(%why, rows = refused.len(), component, "Embedding backfill: rows left out for their protection level; dedup compares their names only");
    }
    Ok(embedded)
}

/// `ensureSkillEmbeddings()`: DB skills whose embedding is missing or whose
/// `description_hash` no longer matches.
pub(super) async fn ensure_skill_embeddings(db: &PgPool) -> Result<usize, Failure> {
    if !crate::routes::knowledge::embedding_on(db).await? {
        return Ok(0);
    }
    let all: Vec<(String, String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT id, name, description, description_hash, description_embedding IS NULL FROM skills",
    )
    .fetch_all(db)
    .await?;
    let mut stale = Vec::new();
    for (id, name, description, ..) in
        all.into_iter()
            .filter(|(id, name, description, hash, missing)| {
                !id.starts_with("external:")
                    && (*missing
                        || hash.as_deref() != Some(description_hash(name, description).as_str()))
            })
    {
        let carries = super::skill_content(db, &id).await;
        stale.push((id, name, description, carries));
    }
    embed_rows(stale, "skill-embeddings", |id, name, description, vector| async move {
        sqlx::query(
            "UPDATE skills SET description_embedding = $2::vector, description_hash = $3, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(vector)
        .bind(description_hash(&name, &description))
        .execute(db)
        .await
        .map(drop)
    })
    .await
}

/// `skillDescriptionHash`.
fn description_hash(name: &str, description: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{name}\n{description}")))
}

/// `ensureProposalEmbeddings(userId)`: open or still-suppressed rejected
/// non-patch proposals without an embedding, newest first.
pub(super) async fn ensure_proposal_embeddings(db: &PgPool, user: &str) -> Result<usize, Failure> {
    if !crate::routes::knowledge::embedding_on(db).await? {
        return Ok(0);
    }
    let found: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, name, description FROM skill_proposals
          WHERE user_id = $1::uuid AND kind <> 'patch' AND embedding IS NULL
            AND (status IN ('pending', 'candidate') OR (status = 'rejected' AND rejected_until > now()))
          ORDER BY created_at DESC",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let mut rows = Vec::with_capacity(found.len());
    for (id, name, description) in found {
        let carries = super::proposal_content(db, &id).await;
        rows.push((id, name, description, carries));
    }
    embed_rows(rows, "proposal-embeddings", |id, name, description, vector| async move {
        // Only while the text is the one embedded.
        sqlx::query(
            "UPDATE skill_proposals SET embedding = $2::vector WHERE id = $1::uuid AND name = $3 AND description = $4",
        )
        .bind(id)
        .bind(vector)
        .bind(name)
        .bind(description)
        .execute(db)
        .await
        .map(drop)
    })
    .await
}

// ── lesson notes ──────────────────────────────────────────────────────

/// `liveLessonsOf(userId)` over `notes n`, `$1` the user.
const LIVE_LESSONS: &str = "n.user_id = $1::uuid AND n.note_kind = 'lesson' AND n.archived_at IS NULL
    AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))";

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `appendRefs`: each of `added` moved to (or put at) the end, newest last,
/// at most [`MAX_LESSON_REFS`].
fn append_refs(list: &[String], added: &[String]) -> Vec<String> {
    let mut out: Vec<String> = list
        .iter()
        .filter(|i| !added.contains(i))
        .cloned()
        .collect();
    for item in added {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out[out.len().saturating_sub(MAX_LESSON_REFS)..].to_vec()
}

/// `LessonFrontmatter` without `mergedInto` (`IncomingEvidence`).
#[derive(Debug, PartialEq)]
struct Evidence {
    kind: String,
    sightings: f64,
    sessions: Vec<String>,
    learning_job_ids: Vec<String>,
    sources: Vec<String>,
}

/// `lessonFrontmatterOf(frontmatter, fallbackKind)`.
fn evidence_of(fm: &Value, fallback: &str) -> Evidence {
    let legacy = |key: &str| -> Vec<String> {
        fm.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .into_iter()
            .collect()
    };
    let kind = fm
        .get("lessonKind")
        .and_then(Value::as_str)
        .filter(|k| LESSON_KINDS.contains(k))
        .unwrap_or(fallback);
    let sightings = fm
        .get("sightings")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 1.0)
        .map_or(1.0, f64::floor);
    Evidence {
        kind: kind.to_owned(),
        sightings,
        sessions: append_refs(&legacy("sessionId"), &strings(fm.get("sessions"))),
        learning_job_ids: append_refs(&legacy("learningJobId"), &strings(fm.get("learningJobIds"))),
        sources: append_refs(&[], &strings(fm.get("sources"))),
    }
}

/// `mergedFrontmatter(target, incoming)`.
fn merged_frontmatter(target: &Value, incoming: &Evidence) -> Map<String, Value> {
    let current = evidence_of(target, &incoming.kind);
    let mut out = target.as_object().cloned().unwrap_or_default();
    out.remove("sessionId");
    out.remove("learningJobId");
    out.insert("lessonKind".into(), json!(current.kind));
    out.insert(
        "sightings".into(),
        json!(current.sightings + incoming.sightings),
    );
    out.insert(
        "sessions".into(),
        json!(append_refs(&current.sessions, &incoming.sessions)),
    );
    out.insert(
        "learningJobIds".into(),
        json!(append_refs(
            &current.learning_job_ids,
            &incoming.learning_job_ids
        )),
    );
    out.insert(
        "sources".into(),
        json!(append_refs(&current.sources, &incoming.sources)),
    );
    out
}

/// `EVIDENCE_FOOTER`.
static FOOTER: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(r"\s*\n?Evidence: session [^\n]*\. Learning check [^\s.]+\.\s*$").ok()
});

/// A line recording what somebody decided. No prune drops one.
const DECIDED: &str = r"\m(decided|approved|rejected)\M";
static DECIDED_LINE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\b(decided|approved|rejected)\b").ok());
const KEPT_HEADING: &str = "Decisions kept word for word:";

/// A line without its list marker, for listing it again.
fn unmarked(line: &str) -> &str {
    let line = line.trim();
    ["- ", "* ", "• "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
        .unwrap_or(line)
        .trim()
}

/// A line's words: a change of case or spacing is not a change of wording.
fn wording(line: &str) -> String {
    let words: Vec<&str> = unmarked(line).split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// `merged` with every decision line of `originals` in it: the ones it
/// dropped or reworded are listed under [`KEPT_HEADING`]. Nothing is cut to
/// make room, so such a note can pass `MAX_LESSON_CHARS`.
fn keep_decisions(merged: &str, originals: [&str; 2]) -> String {
    let Some(decided) = DECIDED_LINE.as_ref() else {
        return merged.to_owned();
    };
    let mut present: HashSet<String> = merged.lines().map(wording).collect();
    let originals: Vec<String> = originals.iter().map(|body| strip_footer(body)).collect();
    let missing: Vec<&str> = originals
        .iter()
        .flat_map(|o| o.lines())
        .filter(|line| decided.is_match(line) && present.insert(wording(line)))
        .map(unmarked)
        .collect();
    if missing.is_empty() {
        return merged.to_owned();
    }
    format!("{merged}\n\n{KEPT_HEADING}\n- {}", missing.join("\n- "))
}

/// `stripEvidenceFooter`.
fn strip_footer(body: &str) -> String {
    let mut out = body.to_owned();
    if let Some(re) = FOOTER.as_ref() {
        while re.is_match(&out) {
            out = re.replace(&out, "").into_owned();
        }
    }
    out.trim_end().to_owned()
}

/// `sameLessonText`.
fn same_lesson_text(a: &str, b: &str) -> bool {
    let norm = |t: &str| {
        strip_footer(t)
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    norm(a) == norm(b)
}

/// `knownDistinct`.
fn known_distinct(a: &Value, b: &Value) -> bool {
    let lists = |x: &Value, other: &Value| {
        strings(x.get("frontmatter").and_then(|f| f.get("distinctFrom")))
            .iter()
            .any(|i| i == text(other, "id"))
    };
    lists(a, b) && lists(b, a)
}

/// `noteLevelDuplicate`.
fn note_level_duplicate(na: i32, ma: i32, nb: i32, mb: i32) -> bool {
    if na == 0 || nb == 0 {
        return false;
    }
    if na <= nb { ma == na } else { mb == nb }
}

/// `betterLessonTarget`: pinned, then seen more often, then older, ids
/// breaking a tie.
fn better_lesson_target(p: &Value, q: &Value) -> bool {
    let pinned = |n: &Value| n.get("pinned").and_then(Value::as_bool).unwrap_or(false);
    if pinned(p) != pinned(q) {
        return pinned(p);
    }
    let seen =
        |n: &Value| evidence_of(n.get("frontmatter").unwrap_or(&Value::Null), "fact").sightings;
    match seen(p).total_cmp(&seen(q)) {
        std::cmp::Ordering::Equal => {}
        o => return o.is_gt(),
    }
    let (cp, cq) = (text(p, "createdAt"), text(q, "createdAt"));
    if cp == cq {
        text(p, "id") < text(q, "id")
    } else {
        cp < cq
    }
}

/// `LessonMergeDecision`; the reason is the degradation, when any.
#[derive(Debug, PartialEq)]
enum Decision {
    /// No model to ask in the notes' workspace: nothing was sent.
    NoModel,
    /// No model may read this pair at its protection level.
    Refused,
    Merged(String, String),
    Unchanged(Option<&'static str>),
    Distinct(Option<&'static str>),
}

/// `interpretLessonMergeReply` as a decision (`decideLessonMerge`'s mapping
/// of a model reply).
fn interpret_lesson(raw: &str, finish: &str, allow_distinct: bool) -> Result<Decision, ModelReply> {
    const SCHEMA: &str = "verdict, title and content are required";
    let m = match read_json(raw, finish) {
        Ok(m) => m,
        Err(ModelReply::Malformed("")) => return Err(ModelReply::Malformed(SCHEMA)),
        Err(r) => return Err(r),
    };
    let (Some(verdict), Some(Value::String(t)), Some(Value::String(c))) = (
        m.get("verdict").and_then(Value::as_str),
        m.get("title"),
        m.get("content"),
    ) else {
        return Err(ModelReply::Malformed(SCHEMA));
    };
    match verdict {
        "distinct" if allow_distinct => Ok(Decision::Distinct(None)),
        "distinct" | "unchanged" => Ok(Decision::Unchanged(None)),
        "merged" => {
            let pii = |s: &str| octipus_memory::pii::filter_pii(s).0;
            let cap =
                |s: String, n: usize| s[..octipus_models::js::utf16_to_byte(&s, n)].to_owned();
            let title = cap(pii(js_trim(t)), 150);
            let content = cap(pii(&strip_footer(js_trim(c))), MAX_LESSON_CHARS);
            if title.is_empty() || content.is_empty() {
                return Err(ModelReply::Malformed(
                    "a merged reply needs a title and content",
                ));
            }
            Ok(Decision::Merged(title, content))
        }
        _ => Err(ModelReply::Malformed(SCHEMA)),
    }
}

/// `decideLessonMerge(existing, incoming, ctx)`.
async fn decide_lesson_merge(
    state: &Arc<AppState>,
    db: &PgPool,
    target: &Value,
    absorbed: &Value,
    allow_distinct: bool,
) -> Result<Decision, Failure> {
    let side = |n: &Value| {
        json!({
            "title": text(n, "title"),
            "content": strip_footer(text(n, "body")),
            "kind": evidence_of(n.get("frontmatter").unwrap_or(&Value::Null), "fact").kind,
        })
    };
    let input = json!({ "allowDistinct": allow_distinct, "existing": side(target), "incoming": side(absorbed) }).to_string();
    let id = text(target, "id");
    let carries = note_content(db, target)
        .await
        .and(note_content(db, absorbed).await);
    let call = call_merge_model(
        state,
        db,
        LESSON_PROMPT,
        input,
        text(target, "userId"),
        target.get("workspaceId").and_then(Value::as_str),
        "lesson-note-merge",
        id,
        carries,
    )
    .await?;
    let reply = match call {
        Call::Reply(content, finish) => interpret_lesson(&content, &finish, allow_distinct),
        Call::NoModel => {
            tracing::warn!(note_id = id, "Lesson note merge: no background model");
            return Ok(Decision::NoModel);
        }
        // Logged with the reason, both.
        Call::Unusable(_) => return Ok(Decision::NoModel),
        Call::Refused(_) => return Ok(Decision::Refused),
        Call::ModelError => Err(ModelReply::ModelError),
    };
    let failed = match reply {
        Ok(decision) => return Ok(decision),
        Err(r) => r,
    };
    let (reason, detail) = match failed {
        ModelReply::Truncated => ("truncated", ""),
        ModelReply::Malformed(d) => ("malformed", d),
        _ => ("model_error", ""),
    };
    if allow_distinct {
        tracing::warn!(
            note_id = id,
            reason,
            detail,
            "Lesson note merge: the merge model could not judge a related pair; keeping them apart"
        );
        return Ok(Decision::Distinct(Some(reason)));
    }
    tracing::warn!(
        note_id = id,
        reason,
        detail,
        "Lesson note merge degraded to a count-only merge"
    );
    Ok(Decision::Unchanged(Some(reason)))
}

/// `getNoteRepository().getById(userId, id)`: the owner's note in any
/// personal workspace.
async fn note_by_id(db: &PgPool, user: &str, id: &str) -> Result<Option<Value>, Failure> {
    let found: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE n.id = $2::uuid AND {OWNER} LIMIT 1"
    )))
    .bind(user)
    .bind(id)
    .fetch_optional(db)
    .await?;
    found
        .map(|t| serde_json::from_str(&t).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

/// `casFrontmatter`: write `next(frontmatter)` only while it is the one
/// read; re-read and applied once more on a concurrent change.
async fn cas_frontmatter(
    db: &PgPool,
    note: &Value,
    next: impl Fn(&Value) -> Map<String, Value>,
) -> Result<(), Failure> {
    let (id, user) = (text(note, "id"), text(note, "userId"));
    let mut current = note
        .get("frontmatter")
        .cloned()
        .unwrap_or_else(|| json!({}));
    for attempt in 0..2 {
        if attempt > 0 {
            let Some(row) = note_by_id(db, user, id).await? else {
                return Err(Failure::internal(format!(
                    "Lesson note {id} vanished during a merge"
                )));
            };
            current = row.get("frontmatter").cloned().unwrap_or_else(|| json!({}));
        }
        let hit = sqlx::query(
            "UPDATE notes SET frontmatter = $3::jsonb WHERE id = $1::uuid AND user_id = $2::uuid AND frontmatter = $4::jsonb",
        )
        .bind(id)
        .bind(user)
        .bind(Value::Object(next(&current)).to_string())
        .bind(current.to_string())
        .execute(db)
        .await?
        .rows_affected();
        if hit > 0 {
            return Ok(());
        }
    }
    Err(Failure::internal(format!(
        "Lesson note {id} changed twice while a merge was counting into it; this sighting was not counted"
    )))
}

/// `writeLessonMerge(target, text, incoming, { onConcurrentChange: 'skip' })`:
/// whether it wrote.
async fn write_lesson_merge(
    db: &PgPool,
    target: &Value,
    merged: Option<(&str, &str)>,
    incoming: &Evidence,
    carries: Content,
) -> Result<bool, Failure> {
    let (id, user) = (text(target, "id"), text(target, "userId"));
    let Some(current) = note_by_id(db, user, id).await? else {
        return Err(Failure::internal(format!(
            "Lesson note {id} vanished during a merge"
        )));
    };
    if merged.is_some() && text(&current, "bodySha256") != text(target, "bodySha256") {
        return Ok(false);
    }
    let mut tags = strings(current.get("tags"));
    if !tags.iter().any(|t| t == LESSON_TAG) {
        tags.push(LESSON_TAG.into());
    }
    let body = match merged {
        Some((_, content)) => content.to_owned(),
        None => strip_footer(text(&current, "body")),
    };
    let saved = save(
        db,
        Scope {
            user,
            ws: target.get("workspaceId").and_then(Value::as_str),
        },
        SaveInput {
            id: Some(id),
            slug: None,
            title: merged.map_or(text(&current, "title"), |m| m.0),
            body: Some(&body),
            note_kind: Some("lesson"),
            note_date: None,
            tags,
            frontmatter: None,
            create_only: false,
            if_sha: None,
            defer_index: false,
            created_by_agent_id: None,
            refuse_markers: false,
            // The target's own origins are in the note.
            carries,
        },
    )
    .await?
    .map_err(|_| {
        Failure::internal(format!(
            "Lesson note {id} could not be saved during a merge"
        ))
    })?;
    let rewrite = merged.is_some();
    cas_frontmatter(db, &saved.note, |fm| {
        let mut next = merged_frontmatter(fm, incoming);
        if rewrite {
            next.remove("distinctFrom");
        }
        next
    })
    .await?;
    Ok(true)
}

/// `recordDistinctLessons`.
async fn record_distinct(db: &PgPool, a: &Value, b: &Value) -> Result<(), Failure> {
    for (x, other) in [(a, b), (b, a)] {
        let Some(note) = note_by_id(db, text(x, "userId"), text(x, "id")).await? else {
            continue;
        };
        let other = text(other, "id").to_owned();
        cas_frontmatter(db, &note, |fm| {
            let mut next = fm.as_object().cloned().unwrap_or_default();
            let list = append_refs(
                &strings(fm.get("distinctFrom")),
                std::slice::from_ref(&other),
            );
            next.insert("distinctFrom".into(), json!(list));
            next
        })
        .await?;
    }
    Ok(())
}

/// `AbsorbLessonResult`.
enum LessonOutcome {
    /// [`Decision::NoModel`].
    NoModel,
    /// [`Decision::Refused`].
    Refused,
    Distinct,
    NotLive,
    Deferred,
    Merged,
}

/// `absorbLessonNote(absorbed, target, { allowDistinct })`.
async fn absorb_lesson(
    state: &Arc<AppState>,
    db: &PgPool,
    absorbed: &Value,
    target: &Value,
    allow_distinct: bool,
) -> Result<LessonOutcome, Failure> {
    let (aid, tid, user) = (
        text(absorbed, "id"),
        text(target, "id"),
        text(target, "userId"),
    );
    let decision = if same_lesson_text(text(absorbed, "body"), text(target, "body")) {
        Decision::Unchanged(None)
    } else {
        decide_lesson_merge(state, db, target, absorbed, allow_distinct).await?
    };
    let merged = match &decision {
        Decision::NoModel => return Ok(LessonOutcome::NoModel),
        Decision::Refused => return Ok(LessonOutcome::Refused),
        Decision::Distinct(reason) => {
            // The model's own verdict is kept; "could not judge" is asked again next run.
            if reason.is_none() {
                record_distinct(db, target, absorbed).await?;
            }
            return Ok(LessonOutcome::Distinct);
        }
        Decision::Unchanged(Some(reason)) => {
            tracing::warn!(
                note_id = tid,
                absorbed = aid,
                reason,
                "Lesson note consolidation: the merge model could not judge two different texts; both kept for a later run"
            );
            return Ok(LessonOutcome::Deferred);
        }
        Decision::Unchanged(None) => None,
        Decision::Merged(t, c) => Some((t.as_str(), c.as_str())),
    };
    // The absorbed note is archived either way: its decisions, and the
    // target's own through a rewrite, stay in what is left.
    let base = merged.map_or_else(
        || strip_footer(text(target, "body")),
        |(_, content)| content.to_owned(),
    );
    let kept = keep_decisions(&base, [text(target, "body"), text(absorbed, "body")]);
    let merged = if merged.is_some() || kept != base {
        let title = merged.map_or_else(|| text(target, "title"), |(title, _)| title);
        Some((title, kept.as_str()))
    } else {
        None
    };
    let live: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM notes n WHERE n.id IN ($2::uuid, $3::uuid) AND {LIVE_LESSONS}"
    )))
    .bind(user)
    .bind(tid)
    .bind(aid)
    .fetch_one(db)
    .await?;
    if live < 2 {
        return Ok(LessonOutcome::NotLive);
    }
    let incoming = evidence_of(absorbed.get("frontmatter").unwrap_or(&Value::Null), "fact");
    let carries = note_content(db, absorbed).await;
    if !write_lesson_merge(db, target, merged, &incoming, carries).await? {
        tracing::warn!(
            note_id = tid,
            absorbed = aid,
            "Lesson note consolidation: the target changed while the model answered; both kept for a later run"
        );
        return Ok(LessonOutcome::Deferred);
    }
    let gone = sqlx::query(
        "UPDATE notes SET archived_at = now(), updated_at = now(),
            frontmatter = (frontmatter - 'archivedBy') || jsonb_build_object('mergedInto', $3::text)
          WHERE id = $1::uuid AND user_id = $2::uuid AND archived_at IS NULL",
    )
    .bind(aid)
    .bind(text(absorbed, "userId"))
    .bind(tid)
    .execute(db)
    .await?
    .rows_affected();
    if gone == 0 {
        tracing::warn!(
            note_id = tid,
            absorbed = aid,
            "Lesson note consolidation: the absorbed note was archived or removed while it was merged; its evidence is in the target"
        );
    }
    tracing::info!(
        note_id = tid,
        absorbed = aid,
        rewritten = merged.is_some(),
        "Lesson note absorbed into another"
    );
    Ok(LessonOutcome::Merged)
}

/// `consolidateLessonNotes(userId, { maxMerges })`: notes absorbed.
#[allow(clippy::too_many_lines)] // the pair query and the greedy loop
async fn consolidate_lessons(
    state: &Arc<AppState>,
    db: &PgPool,
    user: &str,
    (duplicate, related): (f64, f64),
    max_merges: usize,
) -> Result<usize, Failure> {
    let mut merged = 0;
    let mut calls = 0;
    let mut skipped: HashSet<(String, String)> = HashSet::new();
    // Workspaces without a model to ask: no more pairs of theirs in this run.
    let mut no_model: HashSet<String> = HashSet::new();
    let threshold = related.min(duplicate);
    let mut merged_this_round = true;
    while merged_this_round && merged < max_merges {
        merged_this_round = false;
        let mut pairs: Vec<(String, String, f64, i32, i32, i32, i32)> = sqlx::query_as(
            "WITH live AS (
               SELECT n.id, n.workspace_id FROM notes n
                WHERE n.user_id = $1::uuid AND n.note_kind = 'lesson' AND n.archived_at IS NULL
                  AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))
             ),
             chunks AS (
               SELECT l.id, l.workspace_id, e.id AS chunk, e.embedding FROM live l
                 JOIN embeddings e ON e.source_id = 'note:' || l.id::text AND e.purpose = 'lesson' AND e.user_id = $1::uuid
             ),
             sims AS (
               SELECT a.id AS a, b.id AS b, a.chunk AS ac, b.chunk AS bc, 1 - (a.embedding <=> b.embedding) AS s
                 FROM chunks a
                 JOIN chunks b ON a.id < b.id AND a.workspace_id IS NOT DISTINCT FROM b.workspace_id
                  AND vector_dims(a.embedding) = vector_dims(b.embedding)
             ),
             pairs AS (SELECT a, b, max(s) AS similarity FROM sims GROUP BY a, b HAVING max(s) >= $2)
             SELECT p.a::text, p.b::text, p.similarity::float8,
               (SELECT count(*) FROM chunks c WHERE c.id = p.a)::int,
               (SELECT count(*) FROM chunks c WHERE c.id = p.b)::int,
               (SELECT count(DISTINCT ac) FROM sims x WHERE x.a = p.a AND x.b = p.b AND x.s >= $3)::int,
               (SELECT count(DISTINCT bc) FROM sims x WHERE x.a = p.a AND x.b = p.b AND x.s >= $3)::int
             FROM pairs p ORDER BY p.similarity DESC, p.a, p.b",
        )
        .bind(user)
        .bind(threshold)
        .bind(duplicate)
        .fetch_all(db)
        .await?;
        pairs.retain(|p| !skipped.contains(&(p.0.clone(), p.1.clone())));
        if pairs.is_empty() {
            break;
        }
        let ids: Vec<String> = pairs
            .iter()
            .flat_map(|p| [p.0.clone(), p.1.clone()])
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let rows: HashMap<String, Value> = sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM notes n WHERE n.id::text = ANY($2) AND {LIVE_LESSONS}"
        )))
        .bind(user)
        .bind(&ids)
        .fetch_all(db)
        .await?
        .into_iter()
        .filter_map(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|v| (text(&v, "id").to_owned(), v))
        .collect();
        let best = |a: &str, b: &str| -> Option<&Value> {
            match (rows.get(a), rows.get(b)) {
                (Some(x), Some(y)) => Some(if better_lesson_target(x, y) { x } else { y }),
                (x, y) => x.or(y),
            }
        };
        pairs.sort_by(|p, q| {
            if let (Some(bp), Some(bq)) = (best(&p.0, &p.1), best(&q.0, &q.1))
                && text(bp, "id") != text(bq, "id")
            {
                return if better_lesson_target(bp, bq) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
            q.2.total_cmp(&p.2)
        });
        let mut touched: HashSet<String> = HashSet::new();
        for (a, b, similarity, na, nb, ma, mb) in &pairs {
            if merged >= max_merges {
                break;
            }
            if touched.contains(a) || touched.contains(b) {
                continue;
            }
            let (Some(x), Some(y)) = (rows.get(a), rows.get(b)) else {
                continue;
            };
            let key = (a.clone(), b.clone());
            let (target, absorbed) = if better_lesson_target(x, y) {
                (x, y)
            } else {
                (y, x)
            };
            // The user's pin is their choice: never archived by a merge.
            if absorbed
                .get("pinned")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || known_distinct(x, y)
            {
                skipped.insert(key);
                continue;
            }
            let asks = !same_lesson_text(text(x, "body"), text(y, "body"));
            // Both notes of a pair are in the same workspace.
            let workspace = text(target, "workspaceId");
            if asks && (calls >= MAX_LESSON_MERGE_CALLS || no_model.contains(workspace)) {
                continue;
            }
            let allow_distinct =
                *similarity < duplicate || !note_level_duplicate(*na, *ma, *nb, *mb);
            let outcome = absorb_lesson(state, db, absorbed, target, allow_distinct).await?;
            calls += usize::from(
                asks && !matches!(outcome, LessonOutcome::NoModel | LessonOutcome::Refused),
            );
            match outcome {
                LessonOutcome::NoModel => {
                    no_model.insert(workspace.to_owned());
                }
                LessonOutcome::Distinct | LessonOutcome::Deferred | LessonOutcome::Refused => {
                    skipped.insert(key);
                }
                LessonOutcome::NotLive => {
                    touched.insert(a.clone());
                    touched.insert(b.clone());
                }
                LessonOutcome::Merged => {
                    touched.insert(a.clone());
                    touched.insert(b.clone());
                    merged += 1;
                    merged_this_round = true;
                }
            }
        }
        if calls >= MAX_LESSON_MERGE_CALLS {
            tracing::info!(
                user_id = user,
                calls,
                "Lesson note consolidation: the run's merge-model calls are spent; the rest waits for the next run"
            );
        }
    }
    Ok(merged)
}

/// `expireLessonNotes(userId)`: unpinned lesson notes neither updated nor
/// shown within `learning.lessonTtlDays` archived as `archivedBy: 'expiry'`.
/// One that records a decision stays.
async fn expire_lessons(state: &AppState, db: &PgPool, user: &str) -> Result<usize, Failure> {
    let ttl = learning(state, "lessonTtlDays", 90.0).await;
    if ttl <= 0.0 {
        return Ok(0);
    }
    let archived = sqlx::query(AssertSqlSafe(format!(
        "WITH c AS (SELECT now() - $2::float8 * interval '1 day' AS cutoff)
         UPDATE notes n SET archived_at = now(), updated_at = now(),
                frontmatter = n.frontmatter || '{{\"archivedBy\":\"expiry\"}}'::jsonb
           FROM c
          WHERE {LIVE_LESSONS} AND n.pinned = false AND n.updated_at < c.cutoff
            AND coalesce(n.frontmatter->>'lessonKind', '') <> 'decision' AND n.body !~* '{DECIDED}'
            AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.source_id = 'note:' || n.id::text
                 AND e.user_id = $1::uuid AND e.last_accessed_at >= c.cutoff)"
    )))
    .bind(user)
    .bind(ttl)
    .execute(db)
    .await?
    .rows_affected();
    let archived = usize::try_from(archived).unwrap_or(usize::MAX);
    if archived > 0 {
        tracing::info!(
            user_id = user,
            archived,
            lesson_ttl_days = ttl,
            "Unused lesson notes archived"
        );
    }
    Ok(archived)
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_keeps_every_decision_word_for_word() {
        let target = "Deploys.\n- We decided to deploy on Mondays.\nUse the script.";
        let absorbed = "* The owner rejected Friday deploys.\n- we decided  to deploy on mondays.";
        let kept = keep_decisions("Deploy on Mondays with the script.", [target, absorbed]);
        assert_eq!(
            kept,
            format!(
                "Deploy on Mondays with the script.\n\n{KEPT_HEADING}\n- We decided to deploy on Mondays.\n- The owner rejected Friday deploys."
            )
        );
        // What is already there is not listed again.
        assert_eq!(keep_decisions(&kept, [target, absorbed]), kept);
        assert_eq!(
            keep_decisions("Short.", ["nothing here", "still undecided"]),
            "Short."
        );
    }

    #[test]
    fn lesson_helpers_follow_node() {
        let refs = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            append_refs(&refs(&["a", "b", "c"]), &refs(&["b", "d"])),
            refs(&["a", "c", "b", "d"])
        );
        let fm = json!({ "sessionId": "s0", "sessions": ["s1"], "sightings": 2.7, "lessonKind": "odd", "keep": 1 });
        let e = evidence_of(&fm, "decision");
        assert_eq!(
            (e.kind.as_str(), e.sightings, e.sessions.clone()),
            ("decision", 2.0, refs(&["s0", "s1"]))
        );
        assert_eq!(
            evidence_of(&json!({ "sightings": 0 }), "fact").sightings,
            1.0
        );
        let merged = merged_frontmatter(
            &fm,
            &Evidence {
                sightings: 3.0,
                sessions: refs(&["s1", "s9"]),
                ..e
            },
        );
        assert_eq!(merged.get("sessionId"), None);
        assert_eq!(merged["sightings"], json!(5.0));
        assert_eq!(merged["sessions"], json!(["s0", "s1", "s9"]));
        assert_eq!(merged["keep"], json!(1));

        let footer = "Use X.\n\nEvidence: session abc; def. Learning check j1.\n";
        assert_eq!(strip_footer(footer), "Use X.");
        assert!(same_lesson_text(footer, "use   x."));
        assert!(!same_lesson_text("a", "b"));
        assert!(note_level_duplicate(1, 1, 3, 0));
        assert!(!note_level_duplicate(2, 1, 3, 3));
        assert!(note_level_duplicate(3, 0, 2, 2));
        assert!(!note_level_duplicate(0, 0, 1, 1));

        let a = json!({ "id": "a", "frontmatter": { "distinctFrom": ["b"] } });
        let b = json!({ "id": "b", "frontmatter": { "distinctFrom": ["a"] } });
        assert!(known_distinct(&a, &b));
        assert!(!known_distinct(
            &a,
            &json!({ "id": "b", "frontmatter": {} })
        ));
        let pinned = json!({ "id": "z", "pinned": true, "createdAt": "2026", "frontmatter": {} });
        let seen = json!({ "id": "a", "pinned": false, "createdAt": "2025", "frontmatter": { "sightings": 4 } });
        assert!(better_lesson_target(&pinned, &seen));
        let older = json!({ "id": "b", "pinned": false, "createdAt": "2024", "frontmatter": {} });
        assert!(better_lesson_target(&seen, &older));

        assert_eq!(
            interpret_lesson(
                r#"{"verdict":"distinct","title":"","content":""}"#,
                "stop",
                true
            ),
            Ok(Decision::Distinct(None))
        );
        assert_eq!(
            interpret_lesson(
                r#"{"verdict":"distinct","title":"","content":""}"#,
                "stop",
                false
            ),
            Ok(Decision::Unchanged(None))
        );
        assert_eq!(
            interpret_lesson(r#"{"verdict":"merged"}"#, "stop", false),
            Err(ModelReply::Malformed(
                "verdict, title and content are required"
            ))
        );
        assert_eq!(
            interpret_lesson(
                r#"{"verdict":"merged","title":" T ","content":"Body\nEvidence: session s. Learning check j."}"#,
                "stop",
                false
            ),
            Ok(Decision::Merged("T".into(), "Body".into()))
        );
        assert_eq!(
            description_hash("n", "d"),
            format!("{:x}", Sha256::digest(b"n\nd"))
        );
    }
}
