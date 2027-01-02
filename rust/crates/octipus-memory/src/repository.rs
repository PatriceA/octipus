//! `MemoryRepository` (src/core/memory/repository.ts): typed reads and
//! writes over `memories`. The statements are Node's, so a fixed corpus
//! ranks the same in both backends (`tests/memory_parity.rs`).

use serde::Serialize;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};

use crate::Error;

/// Every column but the vector, as Node's `MemoryRecord` serialises it:
/// uuids as text, times as `toISOString()`, `confidence` (a `real`) through
/// its shortest text form, as postgres.js parses it.
const COLUMNS: &str = "id::text AS id, user_id::text AS user_id, workspace_id::text AS workspace_id, agent_scope, \
     fact_type, content, embedding_version, source_message_id::text AS source_message_id, source_quote, kind, status, \
     to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS expires_at, archive_reason, \
     confidence::text AS confidence, \
     to_char(valid_until AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS valid_until, \
     superseded_by::text AS superseded_by, access_count, \
     to_char(last_accessed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS last_accessed_at, \
     to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS created_at, \
     to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS updated_at";

/// `liveRow()`: not superseded, not retired, not past its own end.
const LIVE: &str = "superseded_by IS NULL AND (valid_until IS NULL OR valid_until > now()) \
     AND (expires_at IS NULL OR expires_at > now())";

/// `standingScoreSql`: how often a fact has been reached for, faded (at most
/// by `MAX_STANDING_DECAY` = 0.5) over `STANDING_HORIZON_DAYS` = 180.
const STANDING_SCORE: &str = "(1.0 + LN(1.0 + access_count)) * (1.0 - LEAST(0.5, 0.5 \
     * GREATEST(0, EXTRACT(EPOCH FROM (now() - COALESCE(last_accessed_at, updated_at))) / 86400.0) / 180))";

/// A `memories` row without its embedding (Node's `MemoryRecord`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecord {
    pub id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub agent_scope: Option<String>,
    pub fact_type: String,
    pub content: String,
    pub embedding_version: String,
    pub source_message_id: Option<String>,
    pub source_quote: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub expires_at: Option<String>,
    pub archive_reason: Option<String>,
    pub confidence: Confidence,
    pub valid_until: Option<String>,
    pub superseded_by: Option<String>,
    pub access_count: i32,
    pub last_accessed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A `real` read from its text form, so `0.85` stays `0.85` (as in Node)
/// rather than the `f32` widening `0.8500000238418579`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Confidence(pub f64);

impl<'r> sqlx::FromRow<'r, PgRow> for MemoryRecord {
    fn from_row(r: &'r PgRow) -> Result<Self, sqlx::Error> {
        let confidence: String = r.try_get("confidence")?;
        Ok(Self {
            id: r.try_get("id")?,
            user_id: r.try_get("user_id")?,
            workspace_id: r.try_get("workspace_id")?,
            agent_scope: r.try_get("agent_scope")?,
            fact_type: r.try_get("fact_type")?,
            content: r.try_get("content")?,
            embedding_version: r.try_get("embedding_version")?,
            source_message_id: r.try_get("source_message_id")?,
            source_quote: r.try_get("source_quote")?,
            kind: r.try_get("kind")?,
            status: r.try_get("status")?,
            expires_at: r.try_get("expires_at")?,
            archive_reason: r.try_get("archive_reason")?,
            confidence: Confidence(confidence.parse().map_err(|e| sqlx::Error::ColumnDecode {
                index: "confidence".into(),
                source: Box::new(e),
            })?),
            valid_until: r.try_get("valid_until")?,
            superseded_by: r.try_get("superseded_by")?,
            access_count: r.try_get("access_count")?,
            last_accessed_at: r.try_get("last_accessed_at")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
        })
    }
}

/// A row with its similarity to a query (`1 - cosine distance`; a NaN
/// distance from a zero vector reads as 0).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoredMemory {
    #[serde(flatten)]
    pub row: MemoryRecord,
    pub similarity: f64,
}

struct DistanceRow {
    row: MemoryRecord,
    distance: Option<f64>,
}

impl<'r> sqlx::FromRow<'r, PgRow> for DistanceRow {
    fn from_row(r: &'r PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            row: MemoryRecord::from_row(r)?,
            distance: r.try_get("distance")?,
        })
    }
}

/// `MemoryAccessScope`: whose memories, for which role and workspace.
#[derive(Debug, Clone, Default)]
pub struct MemoryAccessScope {
    pub user_id: String,
    /// Role id; `None` = user-level and global rows only.
    pub agent_scope: Option<String>,
    /// `Some`: rows of this workspace or of none. `None`: every row the user owns.
    pub workspace_id: Option<String>,
}

/// What a writer supplies (`NewMemoryRecord`); the rest are column defaults.
#[derive(Debug, Clone, Default)]
pub struct NewMemoryRecord {
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub agent_scope: Option<String>,
    pub fact_type: String,
    pub content: String,
    pub embedding: Vec<f64>,
    pub embedding_version: String,
    pub source_message_id: Option<String>,
    pub source_quote: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    /// ISO timestamp.
    pub expires_at: Option<String>,
    /// `None` = the column default, 1.0.
    pub confidence: Option<f64>,
    /// ISO timestamp.
    pub valid_until: Option<String>,
}

/// Node's `vectorLiteral`: `None` for an empty vector (no search), an error
/// naming the first component that is not finite.
fn vector_literal(v: &[f64]) -> Result<Option<String>, Error> {
    if v.is_empty() {
        return Ok(None);
    }
    if let Some(i) = v.iter().position(|x| !x.is_finite()) {
        return Err(Error::InvalidVector(format!(
            "memories: queryEmbedding[{i}] is not a finite number"
        )));
    }
    let parts: Vec<String> = v.iter().map(ToString::to_string).collect();
    Ok(Some(format!("[{}]", parts.join(","))))
}

fn similarity_of(distance: Option<f64>) -> f64 {
    let s = 1.0 - distance.unwrap_or(f64::NAN);
    if s.is_finite() { s } else { 0.0 }
}

/// `scopeConditions(scope)` after `WHERE`.
fn push_scope(qb: &mut QueryBuilder<Postgres>, scope: &MemoryAccessScope) {
    qb.push("user_id = ")
        .push_bind(scope.user_id.clone())
        .push("::uuid AND ")
        .push(LIVE);
    match &scope.agent_scope {
        Some(role) if !role.is_empty() => {
            qb.push(" AND (agent_scope IS NULL OR agent_scope = ")
                .push_bind(role.clone())
                .push(")");
        }
        _ => {
            qb.push(" AND agent_scope IS NULL");
        }
    }
    if let Some(ws) = scope.workspace_id.as_deref().filter(|w| !w.is_empty()) {
        qb.push(" AND (workspace_id IS NULL OR workspace_id = ")
            .push_bind(ws.to_owned())
            .push("::uuid)");
    }
}

/// A vector query inside `withFilteredVectorScan('memories', …)`.
async fn scored(db: &PgPool, mut qb: QueryBuilder<Postgres>) -> Result<Vec<ScoredMemory>, Error> {
    let mut tx = db.begin().await?;
    octipus_rag::filtered_vector_scan(&mut tx, "memories", None).await?;
    let rows: Vec<DistanceRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|r| ScoredMemory {
            similarity: similarity_of(r.distance),
            row: r.row,
        })
        .collect())
}

fn select_distance(vec: String) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::new("SELECT ");
    qb.push(COLUMNS)
        .push(", embedding <=> ")
        .push_bind(vec)
        .push("::vector AS distance FROM memories WHERE embedding IS NOT NULL AND ");
    qb
}

/// `searchSimilar`: the judge's top-k (default 5) of one fact type, nearest first.
///
/// # Errors
/// A component that is not finite, or a failed query.
pub async fn search_similar(
    db: &PgPool,
    query_embedding: &[f64],
    scope: &MemoryAccessScope,
    fact_type: &str,
    limit: Option<i64>,
) -> Result<Vec<ScoredMemory>, Error> {
    let Some(vec) = vector_literal(query_embedding)? else {
        return Ok(Vec::new());
    };
    let mut qb = select_distance(vec.clone());
    push_scope(&mut qb, scope);
    qb.push(" AND fact_type = ").push_bind(fact_type.to_owned());
    qb.push(" ORDER BY embedding <=> ")
        .push_bind(vec)
        .push("::vector LIMIT ")
        .push_bind(limit.unwrap_or(5));
    scored(db, qb).await
}

/// `retrieveRelevant`: top-k (default 8) live rows of the scope nearest the
/// turn, any fact type; equal distance falls back to `id DESC`.
///
/// # Errors
/// A component that is not finite, or a failed query.
pub async fn retrieve_relevant(
    db: &PgPool,
    query_embedding: &[f64],
    scope: &MemoryAccessScope,
    limit: Option<i64>,
) -> Result<Vec<ScoredMemory>, Error> {
    let Some(vec) = vector_literal(query_embedding)? else {
        return Ok(Vec::new());
    };
    let mut qb = select_distance(vec.clone());
    push_scope(&mut qb, scope);
    qb.push(" ORDER BY embedding <=> ")
        .push_bind(vec)
        .push("::vector, id DESC LIMIT ")
        .push_bind(limit.unwrap_or(8));
    scored(db, qb).await
}

/// `retrieveTop`: top-N (default 20) live rows of the scope by standing
/// value, then `updated_at DESC`, then `id DESC`.
///
/// # Errors
/// A failed query.
pub async fn retrieve_top(
    db: &PgPool,
    scope: &MemoryAccessScope,
    limit: Option<i64>,
) -> Result<Vec<MemoryRecord>, Error> {
    let mut qb = QueryBuilder::new("SELECT ");
    qb.push(COLUMNS).push(" FROM memories WHERE ");
    push_scope(&mut qb, scope);
    qb.push(" ORDER BY ")
        .push(STANDING_SCORE)
        .push(" DESC, updated_at DESC, id DESC LIMIT ")
        .push_bind(limit.unwrap_or(20));
    Ok(qb.build_query_as().fetch_all(db).await?)
}

/// `recordAccess`: bump `access_count` and `last_accessed_at` in the
/// background; a failure is logged, never returned. Only for rows a turn
/// reached for (see `retrieval`).
pub fn record_access(db: &PgPool, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        let done = sqlx::query(
            "UPDATE memories SET access_count = access_count + 1, last_accessed_at = now()
             WHERE id = ANY($1::text[]::uuid[])",
        )
        .bind(&ids)
        .execute(&db)
        .await;
        if let Err(err) = done {
            tracing::warn!(%err, count = ids.len(), "memories.recordAccess failed (non-fatal)");
        }
    });
}

async fn insert(conn: &mut sqlx::PgConnection, r: &NewMemoryRecord) -> Result<MemoryRecord, Error> {
    let vec = vector_literal(&r.embedding)?
        .ok_or_else(|| Error::InvalidVector("memories: embedding is empty".to_owned()))?;
    insert_row(conn, r, Some(vec)).await
}

async fn insert_row(
    conn: &mut sqlx::PgConnection,
    r: &NewMemoryRecord,
    vec: Option<String>,
) -> Result<MemoryRecord, Error> {
    let sql = format!(
        "INSERT INTO memories (user_id, workspace_id, agent_scope, fact_type, content, embedding, embedding_version,
             source_message_id, source_quote, kind, status, expires_at, confidence, valid_until)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::vector, $7, $8::uuid, $9, $10, $11, $12::timestamptz,
             COALESCE($13::real, 1.0), $14::timestamptz)
         RETURNING {COLUMNS}"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&r.user_id)
        .bind(&r.workspace_id)
        .bind(&r.agent_scope)
        .bind(&r.fact_type)
        .bind(&r.content)
        .bind(vec)
        .bind(&r.embedding_version)
        .bind(&r.source_message_id)
        .bind(&r.source_quote)
        .bind(&r.kind)
        .bind(&r.status)
        .bind(&r.expires_at)
        .bind(r.confidence)
        .bind(&r.valid_until)
        .fetch_one(conn)
        .await?)
}

/// Serialize competing active-turn and checkpoint writes for this owner.
/// A replay of the same evidence must not resurrect a retired fact.
pub(crate) async fn insert_once(db: &PgPool, r: &NewMemoryRecord) -> Result<Option<String>, Error> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT id FROM users WHERE id=$1::uuid FOR UPDATE")
        .bind(&r.user_id)
        .fetch_one(&mut *tx)
        .await?;
    let text = r.embedding.is_empty();
    // Text writes are always grounded in a live message. Serialize with
    // session clear and source deletion before accepting it for future turns.
    if text && sqlx::query("SELECT m.id FROM messages m JOIN sessions s ON s.id=m.session_id
        WHERE m.id=$1::uuid AND s.user_id=$2::uuid AND coalesce(s.protection_level,1)<=1
          AND (m.metadata->>'sessionGeneration'=coalesce(s.context->>'conversationGeneration',s.context->>'clearedAt','')
            OR (m.metadata->>'sessionGeneration' IS NULL AND (s.context->>'clearedAt' IS NULL OR m.created_at>(s.context->>'clearedAt')::timestamptz)))
        FOR SHARE OF s,m")
        .bind(&r.source_message_id).bind(&r.user_id).fetch_optional(&mut *tx).await?.is_none(){
        return Ok(None);
    }
    let sql = format!(
        "SELECT content FROM memories
        WHERE user_id=$1::uuid AND workspace_id IS NOT DISTINCT FROM $2::uuid
          AND agent_scope IS NOT DISTINCT FROM $3
          AND ($5 OR embedding IS NULL)
          AND (source_message_id=$4::uuid OR (({LIVE}) AND fact_type=$6
          AND kind IS NOT DISTINCT FROM $7 AND expires_at IS NOT DISTINCT FROM $8::timestamptz))"
    );
    let existing: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&r.user_id)
        .bind(&r.workspace_id)
        .bind(&r.agent_scope)
        .bind(&r.source_message_id)
        .bind(text)
        .bind(&r.fact_type)
        .bind(&r.kind)
        .bind(&r.expires_at)
        .fetch_all(&mut *tx)
        .await?;
    let key = crate::quote_basis::fact_key(&r.content);
    let exists = existing
        .iter()
        .any(|c| crate::quote_basis::fact_key(c) == key);
    let id = if exists {
        None
    } else {
        Some(
            insert_row(&mut tx, r, vector_literal(&r.embedding)?)
                .await?
                .id,
        )
    };
    tx.commit().await?;
    Ok(id)
}

/// Rank lexical matches outside the standing window, including facts created
/// before a vector provider was installed. Preserve the vector-only ranking
/// when that provider returned results and no text-only fact matched.
pub(crate) async fn matching_text(
    db: &PgPool,
    scope: &MemoryAccessScope,
    query: &str,
    unindexed_only: bool,
    limit: i64,
) -> Result<Vec<MemoryRecord>, Error> {
    let terms: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() >= 3 && s.len() <= 100)
        .take(32)
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::new("SELECT ");
    qb.push(COLUMNS).push(" FROM memories CROSS JOIN LATERAL
        (SELECT count(DISTINCT term) AS hits FROM unnest(")
        .push_bind(terms)
        .push("::text[]) term WHERE term=ANY(regexp_split_to_array(lower(content), '[^[:alnum:]]+'))) matches WHERE hits>0 AND ");
    push_scope(&mut qb, scope);
    if unindexed_only {
        qb.push(" AND embedding IS NULL");
    }
    qb.push(" ORDER BY hits DESC, updated_at DESC, id DESC LIMIT ")
        .push_bind(limit);
    Ok(qb.build_query_as().fetch_all(db).await?)
}

/// `addNew`: insert a fresh fact. Returns the row without its embedding
/// (Node returns it with).
///
/// # Errors
/// An empty or non-finite embedding, or a failed insert.
pub async fn add_new(db: &PgPool, record: &NewMemoryRecord) -> Result<MemoryRecord, Error> {
    let mut conn = db.acquire().await?;
    insert(&mut conn, record).await
}

/// `supersede`: insert the new fact and point the old row at it, in one
/// transaction. `reason` is `superseded` or `contradicted`.
///
/// # Errors
/// An invalid embedding or a failed statement (nothing is written).
pub async fn supersede(
    db: &PgPool,
    old_id: &str,
    new_record: &NewMemoryRecord,
    reason: &str,
) -> Result<MemoryRecord, Error> {
    let mut tx = db.begin().await?;
    let row = insert(&mut tx, new_record).await?;
    sqlx::query(
        "UPDATE memories SET superseded_by = $1::uuid, archive_reason = $2, updated_at = now() WHERE id = $3::uuid",
    )
    .bind(&row.id)
    .bind(reason)
    .bind(old_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// `softDelete`: retire a live row (`valid_until = now()`); a row already
/// retired keeps its reason.
///
/// # Errors
/// A failed update.
pub async fn soft_delete(db: &PgPool, id: &str, reason: Option<&str>) -> Result<(), Error> {
    let sql = format!(
        "UPDATE memories SET valid_until = now(), archive_reason = $2, updated_at = now() WHERE id = $1::uuid AND {LIVE}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reason)
        .execute(db)
        .await?;
    Ok(())
}

/// `markObserved`: a live tentative fact the owner said again.
///
/// # Errors
/// A failed update.
pub async fn mark_observed(db: &PgPool, id: &str) -> Result<(), Error> {
    let sql = format!(
        "UPDATE memories SET status = 'observed', updated_at = now() WHERE id = $1::uuid AND status = 'tentative' AND {LIVE}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// `getById`, without the embedding.
///
/// # Errors
/// A failed query (a malformed id included, as in Node).
pub async fn get_by_id(db: &PgPool, id: &str) -> Result<Option<MemoryRecord>, Error> {
    let sql = format!("SELECT {COLUMNS} FROM memories WHERE id = $1::uuid LIMIT 1");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(db)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_literal_is_nodes() {
        assert_eq!(vector_literal(&[]).unwrap(), None);
        assert_eq!(vector_literal(&[1.0, 0.5]).unwrap().unwrap(), "[1,0.5]");
        let err = vector_literal(&[1.0, f64::NAN]).unwrap_err().to_string();
        assert!(
            err.contains("queryEmbedding[1] is not a finite number"),
            "{err}"
        );
    }

    #[test]
    fn nan_distance_is_no_similarity() {
        assert!((similarity_of(Some(0.25)) - 0.75).abs() < f64::EPSILON);
        assert!(similarity_of(Some(f64::NAN)).abs() < f64::EPSILON);
        assert!(similarity_of(None).abs() < f64::EPSILON);
    }
}
