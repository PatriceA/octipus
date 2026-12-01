//! The searches of `EmbeddingService` (src/core/rag/embeddings.ts): the same
//! statements, so the ranking is Postgres's in both backends.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};

use crate::Error;
use crate::scope::{KnowledgeScope, PRODUCT_DOCS_SOURCE, push_read_predicate};

/// The most query lexemes the any-term keyword leg ORs together.
pub const MAX_KEYWORD_LEXEMES: usize = 16;
/// The RRF constant.
const RRF_K: u32 = 60;
/// Rows each leg of `hybrid_search` hands to the fusion.
const HYBRID_LEG_ROWS: i64 = 50;
/// Rows each leg of the any-term search hands to the fusion.
const ANY_TERM_LEG_ROWS: i64 = 50;
/// With a per-source cap, the nearest rows the vector leg reads before capping.
const ANY_TERM_VECTOR_SCAN_ROWS: i64 = 200;

/// `freshnessFactorSql(alias)`: a multiplier in [0.6, 1] for how recently a
/// chunk was verified (`MAX_STALENESS_PENALTY` 0.4 over 365 days).
macro_rules! freshness {
    ($t:literal) => {
        concat!(
            "(1.0 - LEAST(0.4, 0.4 * GREATEST(0, EXTRACT(EPOCH FROM (now() - COALESCE(",
            $t,
            ".last_verified_at, ",
            $t,
            ".created_at))) / 86400.0) / 365))"
        )
    };
}

/// `ageInDaysSql(alias)`.
macro_rules! age_days {
    ($t:literal) => {
        concat!(
            "GREATEST(0, EXTRACT(EPOCH FROM (now() - COALESCE(",
            $t,
            ".last_verified_at, ",
            $t,
            ".created_at))) / 86400.0)"
        )
    };
}

/// A timestamp as JavaScript's `Date#toISOString` prints it.
macro_rules! iso {
    ($t:literal, $col:literal) => {
        concat!(
            "to_char(",
            $t,
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}

/// `notArchivedNoteSql()`: the chunk's source is not an archived note.
pub(crate) const NOT_ARCHIVED: &str = "NOT EXISTS (SELECT 1 FROM notes archived_note WHERE archived_note.archived_at IS NOT NULL AND 'note:' || archived_note.id::text = embeddings.source_id)";

/// Node's `SearchScope`: optional, additive narrowing of a search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchScope {
    /// Only the global product-docs corpus.
    pub global_docs_only: bool,
    /// Only these repositories (`workspace_repos.id`); empty = every repo.
    pub repo_ids: Vec<String>,
    /// The repository visibility boundary: `None` none, `[]` non-repo rows only.
    pub allowed_repo_ids: Option<Vec<String>>,
    /// Do not count the returned rows as accessed.
    pub skip_access: bool,
}

/// Node's `SearchResult` (the fields every search fills).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub id: String,
    pub content: String,
    #[serde(rename = "abstract")]
    pub abstract_text: Option<String>,
    pub purpose: String,
    pub source_id: String,
    /// The raw cosine similarity (`ts_rank_cd` for the keyword-only search).
    pub similarity: f64,
    pub metadata: Value,
    pub section_path: Option<Vec<String>>,
    pub heading_level: Option<i16>,
    pub repo_id: Option<String>,
    /// `None` for the keyword-only search, which does not select it.
    pub last_verified_at: Option<String>,
    pub age_days: Option<i64>,
}

/// One candidate of `hybrid_search_any_term`, carrying its evidence.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnyTermCandidate {
    #[serde(flatten)]
    pub result: SearchResult,
    /// The raw cosine; `None` without a query embedding.
    pub cosine: Option<f64>,
    /// The query lexemes the chunk contains.
    pub matched_lexemes: Vec<String>,
}

/// Node's `AnyTermSearch`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnyTermSearch {
    pub candidates: Vec<AnyTermCandidate>,
    pub query_lexemes: Vec<String>,
    pub keyword_lexemes: Vec<String>,
    pub embedding_error: Option<String>,
}

/// The options of `hybridSearchAnyTerm`.
#[derive(Debug, Clone, PartialEq)]
pub struct AnyTermOptions {
    pub purposes: Vec<String>,
    /// Leave out the product documentation corpus.
    pub exclude_product_docs: bool,
    /// At most this many chunks of one `source_id` in each leg and the result.
    pub per_source: Option<f64>,
    pub alpha: f64,
    pub scope: SearchScope,
    /// Statement budget. Node subtracts the embedding time from its
    /// `timeoutMs`; here the caller embeds first and passes what is left.
    pub timeout: Option<Duration>,
}

impl Default for AnyTermOptions {
    fn default() -> Self {
        Self {
            purposes: Vec::new(),
            exclude_product_docs: false,
            per_source: None,
            alpha: 0.6,
            scope: SearchScope::default(),
            timeout: None,
        }
    }
}

/// `keywordLegLexemes`: at most `MAX_KEYWORD_LEXEMES` distinct lexemes, the
/// ones holding a digit first, then longer before shorter, then by UTF-16
/// code units (JavaScript's `<`).
#[must_use]
pub fn keyword_leg_lexemes(lexemes: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out: Vec<&String> = lexemes.iter().filter(|l| seen.insert(l.as_str())).collect();
    let digit = |s: &str| s.chars().any(char::is_numeric);
    out.sort_by(|a, b| {
        digit(b)
            .cmp(&digit(a))
            .then_with(|| b.chars().count().cmp(&a.chars().count()))
            .then_with(|| a.encode_utf16().cmp(b.encode_utf16()))
    });
    out.into_iter().take(MAX_KEYWORD_LEXEMES).cloned().collect()
}

/// `[a,b,…]` for `::vector`, after Node's `validateVector`.
pub(crate) fn vector_literal(v: &[f64]) -> Result<String, Error> {
    if v.is_empty() {
        return Err(Error::InvalidVector("Vector must be a non-empty array"));
    }
    if v.iter().any(|x| !x.is_finite()) {
        return Err(Error::InvalidVector(
            "a vector element is not a finite number",
        ));
    }
    let parts: Vec<String> = v.iter().map(ToString::to_string).collect();
    Ok(format!("[{}]", parts.join(",")))
}

/// `purposeSql`: `AND purpose …`, nothing without a filter.
fn push_purposes(qb: &mut QueryBuilder<Postgres>, purposes: &[String]) {
    match purposes {
        [] => {}
        [one] => {
            qb.push(" AND purpose = ").push_bind(one.clone());
        }
        many => {
            qb.push(" AND purpose IN (");
            let mut sep = qb.separated(", ");
            for p in many {
                sep.push_bind(p.clone());
            }
            qb.push(")");
        }
    }
}

/// `globalDocsScopeSql`.
fn push_global_docs(qb: &mut QueryBuilder<Postgres>, scope: &SearchScope) {
    if scope.global_docs_only {
        qb.push(" AND user_id IS NULL AND metadata->>'source' = ")
            .push_bind(PRODUCT_DOCS_SOURCE);
    }
}

fn push_id_list(qb: &mut QueryBuilder<Postgres>, ids: &[String]) {
    qb.push("(");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(id.clone()).push_unseparated("::uuid");
    }
    qb.push(")");
}

/// `repoVisibilitySql`, or `false` when there is no boundary.
fn push_repo_visibility(qb: &mut QueryBuilder<Postgres>, scope: &SearchScope) -> bool {
    match &scope.allowed_repo_ids {
        None => false,
        Some(allowed) if allowed.is_empty() => {
            qb.push("repo_id IS NULL");
            true
        }
        Some(allowed) => {
            qb.push("(repo_id IS NULL OR repo_id IN ");
            push_id_list(qb, allowed);
            qb.push(")");
            true
        }
    }
}

/// `repoScopeSql`: the selected repos, then the visibility boundary.
fn push_repo_scope(qb: &mut QueryBuilder<Postgres>, scope: &SearchScope) {
    if !scope.repo_ids.is_empty() {
        qb.push(" AND repo_id IN ");
        push_id_list(qb, &scope.repo_ids);
    }
    if scope.allowed_repo_ids.is_some() {
        qb.push(" AND ");
        push_repo_visibility(qb, scope);
    }
}

/// The hybrid search filters, each prefixed with ` AND `.
fn push_filters(
    qb: &mut QueryBuilder<Postgres>,
    knowledge: &KnowledgeScope,
    purposes: &[String],
    exclude_product_docs: bool,
    scope: &SearchScope,
) {
    push_purposes(qb, purposes);
    if exclude_product_docs {
        qb.push(" AND metadata->>'source' IS DISTINCT FROM ")
            .push_bind(PRODUCT_DOCS_SOURCE);
    }
    qb.push(" AND ");
    push_read_predicate(qb, knowledge);
    push_global_docs(qb, scope);
    push_repo_scope(qb, scope);
    qb.push(" AND ").push(NOT_ARCHIVED);
}

/// The result columns of table alias `$t`, with `age_days` and the verification time.
macro_rules! result_columns {
    ($t:literal) => {
        concat!(
            $t,
            ".id::text AS id, ",
            $t,
            ".content, ",
            $t,
            ".abstract, ",
            $t,
            ".purpose, ",
            $t,
            ".source_id, ",
            $t,
            ".metadata::text AS metadata, ",
            $t,
            ".section_path, ",
            $t,
            ".heading_level, ",
            $t,
            ".repo_id::text AS repo_id, ",
            iso!($t, ".last_verified_at"),
            " AS last_verified_at, (",
            age_days!($t),
            ")::float8 AS age_days"
        )
    };
}

const RESULT_COLUMNS: &str = result_columns!("e");

/// A number as Node sends it to Postgres: untyped text, which the RRF
/// expressions resolve to `numeric`. Rust's shortest round-trip form parses
/// to the same decimal as JavaScript's `String(n)`.
fn js_number(x: f64) -> String {
    x.to_string()
}

/// JavaScript's `Math.round` of a non-negative number.
#[allow(clippy::cast_possible_truncation)]
fn js_round(x: f64) -> i64 {
    // ponytail: ages are days, far inside i64; NaN maps to 0 like `|| 0`.
    if x.is_finite() {
        (x + 0.5).floor() as i64
    } else {
        0
    }
}

/// `Number(x) || 0`.
fn number_or_zero(row: &PgRow, col: &str) -> Result<f64, sqlx::Error> {
    let v: Option<f64> = row.try_get(col)?;
    Ok(v.filter(|x| !x.is_nan()).unwrap_or(0.0))
}

fn result_from_row(
    row: &PgRow,
    similarity: f64,
    with_age: bool,
) -> Result<SearchResult, sqlx::Error> {
    let metadata: Option<String> = row.try_get("metadata")?;
    let metadata: Option<Value> = metadata
        .map(|m| serde_json::from_str(&m))
        .transpose()
        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    Ok(SearchResult {
        id: row.try_get("id")?,
        content: row.try_get("content")?,
        abstract_text: row.try_get("abstract")?,
        purpose: row.try_get("purpose")?,
        source_id: row.try_get("source_id")?,
        similarity,
        // `(metadata || {})`: a JSON null or false falls back too.
        metadata: match metadata {
            None | Some(Value::Null | Value::Bool(false)) => Value::Object(serde_json::Map::new()),
            Some(Value::String(s)) if s.is_empty() => Value::Object(serde_json::Map::new()),
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => {
                Value::Object(serde_json::Map::new())
            }
            Some(v) => v,
        },
        section_path: row.try_get("section_path")?,
        heading_level: row.try_get("heading_level")?,
        repo_id: row.try_get("repo_id")?,
        last_verified_at: if with_age {
            row.try_get("last_verified_at")?
        } else {
            None
        },
        age_days: if with_age {
            Some(js_round(number_or_zero(row, "age_days")?))
        } else {
            None
        },
    })
}

/// `recordAccess`: bump `access_count` and `last_accessed_at` of the rows a
/// caller got, in the background; a failure is logged, never returned.
pub fn record_access(db: &PgPool, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        let done = sqlx::query(
            "UPDATE embeddings SET access_count = access_count + 1, last_accessed_at = now()
             WHERE id = ANY($1::text[]::uuid[])",
        )
        .bind(&ids)
        .execute(&db)
        .await;
        if let Err(err) = done {
            tracing::warn!(%err, count = ids.len(), "embeddings.recordAccess failed (non-fatal)");
        }
    });
}

/// `withFilteredVectorScan(table, …)`'s transaction settings: with a valid
/// HNSW index on `table`, pgvector ≥ 0.8 scans iteratively in strict order,
/// older versions widen `ef_search`; an optional statement timeout. Node
/// caches the index list for five minutes; this reads it per search (one
/// catalog query). Run it first inside the transaction of the vector query.
///
/// # Errors
/// A failed catalog read or `SET LOCAL`.
pub async fn filtered_vector_scan(
    tx: &mut sqlx::PgConnection,
    table: &str,
    timeout: Option<Duration>,
) -> Result<(), sqlx::Error> {
    if let Some(t) = timeout {
        let ms = t.as_millis().max(1);
        // `SET LOCAL statement_timeout = ms`, with the value bound.
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(ms.to_string())
            .execute(&mut *tx)
            .await?;
    }
    let indexed: Option<String> = sqlx::query_scalar(
        "SELECT (SELECT extversion FROM pg_extension WHERE extname = 'vector')
         WHERE EXISTS (SELECT 1 FROM pg_index i
           JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_class t ON t.oid = i.indrelid
           JOIN pg_am am ON am.oid = c.relam
          WHERE am.amname = 'hnsw' AND i.indisvalid AND t.relname = $1)",
    )
    .bind(table)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    let version = indexed.and_then(|v| {
        let mut parts = v.split('.').map(str::parse::<f64>);
        match (parts.next(), parts.next()) {
            (Some(Ok(major)), Some(Ok(minor))) => Some(major + minor / 100.0),
            _ => None,
        }
    });
    match version {
        Some(v) if v >= 0.08 => {
            sqlx::query("SET LOCAL hnsw.iterative_scan = strict_order")
                .execute(&mut *tx)
                .await?;
        }
        Some(_) => {
            sqlx::query("SET LOCAL hnsw.ef_search = 400")
                .execute(&mut *tx)
                .await?;
        }
        None => {}
    }
    Ok(())
}

/// `search`: vector-only, best `cosine × freshness` first, rows under
/// `min_similarity` (raw cosine) dropped after the limit. Like Node it
/// ignores `global_docs_only`.
///
/// # Errors
/// An invalid vector or a failed query.
pub async fn vector_search(
    db: &PgPool,
    knowledge: &KnowledgeScope,
    query_embedding: &[f64],
    limit: i64,
    purposes: &[String],
    min_similarity: f64,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>, Error> {
    let vec = vector_literal(query_embedding)?;
    let mut qb = QueryBuilder::<Postgres>::new("SELECT 1 - (embeddings.embedding <=> ");
    qb.push_bind(vec.clone())
        .push("::vector) AS similarity, ")
        .push(result_columns!("embeddings"))
        .push(" FROM embeddings WHERE ");
    push_read_predicate(&mut qb, knowledge);
    push_purposes(&mut qb, purposes);
    if !scope.repo_ids.is_empty() {
        qb.push(" AND repo_id IN ");
        push_id_list(&mut qb, &scope.repo_ids);
    }
    if scope.allowed_repo_ids.is_some() {
        qb.push(" AND ");
        push_repo_visibility(&mut qb, scope);
    }
    // Node's ORDER BY splices `1 - (d)` and the freshness factor unparenthesised
    // (`1 - (d) * f`, not `(1 - d) * f`); kept so the order is the same.
    qb.push(" AND ")
        .push(NOT_ARCHIVED)
        .push(" ORDER BY 1 - (embeddings.embedding <=> ")
        .push_bind(vec)
        .push(concat!(
            "::vector) * ",
            freshness!("embeddings"),
            " DESC LIMIT "
        ))
        .push_bind(limit);
    let rows = qb.build().fetch_all(db).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let r = result_from_row(row, number_or_zero(row, "similarity")?, true)?;
        if r.similarity >= min_similarity {
            out.push(r);
        }
    }
    if !scope.skip_access {
        record_access(db, out.iter().map(|r| r.id.clone()).collect());
    }
    Ok(out)
}

/// `ftsSearch`: keyword-only, `ts_rank_cd` of `plainto_tsquery('english')`.
///
/// # Errors
/// A failed query.
pub async fn fts_search(
    db: &PgPool,
    knowledge: &KnowledgeScope,
    query: &str,
    limit: i64,
    purposes: &[String],
    scope: &SearchScope,
) -> Result<Vec<SearchResult>, Error> {
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT id::text AS id, content, abstract, purpose, source_id, metadata::text AS metadata,
             section_path, heading_level, repo_id::text AS repo_id,
             ts_rank_cd(content_tsv, plainto_tsquery('english', ",
    );
    qb.push_bind(query.to_owned())
        .push(")) AS similarity FROM embeddings WHERE content_tsv @@ plainto_tsquery('english', ")
        .push_bind(query.to_owned())
        .push(")");
    push_purposes(&mut qb, purposes);
    qb.push(" AND ");
    push_read_predicate(&mut qb, knowledge);
    push_global_docs(&mut qb, scope);
    push_repo_scope(&mut qb, scope);
    qb.push(" AND ")
        .push(NOT_ARCHIVED)
        .push(" ORDER BY similarity DESC LIMIT ")
        .push_bind(limit);
    let rows = qb.build().fetch_all(db).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        // `ts_rank_cd` is a real; Node parses its shortest text form
        // (`0.1`, not the widened 0.10000000149011612).
        let rank: Option<f32> = row.try_get("similarity")?;
        let rank = rank.map_or(0.0, |r| r.to_string().parse::<f64>().unwrap_or(f64::NAN));
        out.push(result_from_row(
            row,
            if rank.is_nan() { 0.0 } else { rank },
            false,
        )?);
    }
    if !scope.skip_access {
        record_access(db, out.iter().map(|r| r.id.clone()).collect());
    }
    Ok(out)
}

/// `hybridSearch`: the keyword leg (all query terms, `ts_rank_cd`) and the
/// vector leg, 50 rows each, fused by RRF (`alpha` the vector weight) and
/// ranked by `rrf × freshness`. `similarity` is the raw cosine (0 for a
/// keyword-only hit); a row under `min_similarity` is dropped unless it is a
/// keyword hit. Without a query embedding this is `fts_search`, Node's
/// fallback when embedding the query fails.
///
/// # Errors
/// An invalid vector or a failed query.
#[allow(clippy::too_many_arguments)]
pub async fn hybrid_search(
    db: &PgPool,
    knowledge: &KnowledgeScope,
    query: &str,
    query_embedding: Option<&[f64]>,
    limit: i64,
    purposes: &[String],
    alpha: f64,
    min_similarity: f64,
    scope: &SearchScope,
) -> Result<Vec<SearchResult>, Error> {
    let Some(embedding) = query_embedding else {
        return fts_search(db, knowledge, query, limit, purposes, scope).await;
    };
    let vec = vector_literal(embedding)?;
    let mut qb = QueryBuilder::<Postgres>::new(
        "WITH fts AS (SELECT id, row_number() OVER (ORDER BY ts_rank_cd(content_tsv, plainto_tsquery('english', ",
    );
    qb.push_bind(query.to_owned())
        .push(
            ")) DESC) AS rank_fts FROM embeddings WHERE content_tsv @@ plainto_tsquery('english', ",
        )
        .push_bind(query.to_owned())
        .push(")");
    push_filters(&mut qb, knowledge, purposes, false, scope);
    qb.push(" LIMIT ").push_bind(HYBRID_LEG_ROWS);
    qb.push("), vec AS (SELECT id, row_number() OVER (ORDER BY embedding <=> ")
        .push_bind(vec.clone())
        .push("::vector) AS rank_vec, 1 - (embedding <=> ")
        .push_bind(vec.clone())
        .push("::vector) AS cosine_sim FROM embeddings WHERE 1=1");
    push_filters(&mut qb, knowledge, purposes, false, scope);
    qb.push(" ORDER BY embedding <=> ")
        .push_bind(vec)
        .push("::vector LIMIT ")
        .push_bind(HYBRID_LEG_ROWS);
    qb.push(format!(
        "), combined AS (SELECT COALESCE(f.id, v.id) AS id,
           COALESCE(1.0 / ({RRF_K} + f.rank_fts), 0) * "
    ))
    .push_bind(js_number(1.0 - alpha))
    .push("::numeric")
    .push(format!(" + COALESCE(1.0 / ({RRF_K} + v.rank_vec), 0) * "))
    .push_bind(js_number(alpha))
    .push("::numeric")
    .push(
        " AS rrf_score, COALESCE(v.cosine_sim, 0) AS cosine_sim, f.rank_fts IS NOT NULL AS has_fts_match
         FROM fts f FULL OUTER JOIN vec v ON f.id = v.id)
         SELECT c.cosine_sim AS similarity, c.has_fts_match, ",
    )
    .push(RESULT_COLUMNS)
    .push(concat!(
        " FROM combined c JOIN embeddings e ON e.id = c.id ORDER BY c.rrf_score * ",
        freshness!("e"),
        " DESC LIMIT "
    ))
    .push_bind(limit);

    let mut tx = db.begin().await?;
    filtered_vector_scan(&mut tx, "embeddings", None).await?;
    let rows = qb.build().fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let r = result_from_row(row, number_or_zero(row, "similarity")?, true)?;
        let fts_hit: bool = row.try_get("has_fts_match")?;
        if r.similarity >= min_similarity || fts_hit {
            out.push(r);
        }
    }
    if !scope.skip_access {
        record_access(db, out.iter().map(|r| r.id.clone()).collect());
    }
    Ok(out)
}

/// `queryLexemes`: the lexemes `content_tsv` would hold for `text`.
///
/// # Errors
/// A failed query.
pub async fn query_lexemes(db: &PgPool, text: &str) -> Result<Vec<String>, Error> {
    let lx: Option<Vec<String>> =
        sqlx::query_scalar("SELECT tsvector_to_array(to_tsvector('english', $1)) AS lx")
            .bind(text)
            .fetch_one(db)
            .await?;
    Ok(lx.unwrap_or_default())
}

/// `hybridSearchAnyTerm`: the keyword leg matches any of at most
/// `MAX_KEYWORD_LEXEMES` query lexemes (ranked by `ts_rank`), fused with the
/// vector leg by RRF; nothing is dropped for a similarity bar and access is
/// never counted. `query_embedding` is the embedding call's outcome: on
/// `Err` the keyword leg runs alone and `embedding_error` carries why.
///
/// # Errors
/// An invalid vector or a failed query.
#[allow(clippy::too_many_lines)]
pub async fn hybrid_search_any_term(
    db: &PgPool,
    knowledge: &KnowledgeScope,
    query: &str,
    query_embedding: Result<&[f64], String>,
    limit: i64,
    options: &AnyTermOptions,
) -> Result<AnyTermSearch, Error> {
    let all_lexemes = query_lexemes(db, query).await?;
    let keyword_lexemes = keyword_leg_lexemes(&all_lexemes);
    #[allow(clippy::cast_possible_truncation)]
    let cap: Option<i64> = options.per_source.map(|n| (n.floor() as i64).max(1));
    // The capped lexemes OR-ed in tsquery input syntax, each quoted, so a
    // lexeme is matched as it is rather than parsed and stemmed again.
    let tsquery = keyword_lexemes
        .iter()
        .map(|l| format!("'{}'", l.replace('\\', "\\\\").replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(" | ");
    let filters = |qb: &mut QueryBuilder<Postgres>| {
        push_filters(
            qb,
            knowledge,
            &options.purposes,
            options.exclude_product_docs,
            &options.scope,
        );
    };
    let keyword_match = |qb: &mut QueryBuilder<Postgres>| {
        if keyword_lexemes.is_empty() {
            qb.push("FALSE");
        } else {
            qb.push("content_tsv @@ ")
                .push_bind(tsquery.clone())
                .push("::tsquery");
        }
    };
    let keyword_rank = |qb: &mut QueryBuilder<Postgres>| {
        if keyword_lexemes.is_empty() {
            qb.push("0::real");
        } else {
            qb.push("ts_rank(content_tsv, ")
                .push_bind(tsquery.clone())
                .push("::tsquery)");
        }
    };

    let mut qb = QueryBuilder::<Postgres>::new("WITH ");
    match cap {
        None => {
            qb.push("fts AS (SELECT id, row_number() OVER (ORDER BY ");
            keyword_rank(&mut qb);
            qb.push(" DESC) AS rank_fts FROM embeddings WHERE ");
            keyword_match(&mut qb);
            filters(&mut qb);
            qb.push(" ORDER BY ");
            keyword_rank(&mut qb);
            qb.push(" DESC LIMIT ")
                .push_bind(ANY_TERM_LEG_ROWS)
                .push(")");
        }
        Some(cap) => {
            qb.push("fts_ranked AS (SELECT id, ");
            keyword_rank(&mut qb);
            qb.push(" AS r, row_number() OVER (PARTITION BY source_id ORDER BY ");
            keyword_rank(&mut qb);
            qb.push(" DESC) AS in_source FROM embeddings WHERE ");
            keyword_match(&mut qb);
            filters(&mut qb);
            qb.push("), fts AS (SELECT id, row_number() OVER (ORDER BY r DESC) AS rank_fts FROM fts_ranked WHERE in_source <= ")
                .push_bind(cap)
                .push(" ORDER BY r DESC LIMIT ")
                .push_bind(ANY_TERM_LEG_ROWS)
                .push(")");
        }
    }

    let columns = |qb: &mut QueryBuilder<Postgres>| {
        qb.push(RESULT_COLUMNS)
            .push(", ARRAY(SELECT unnest(")
            .push_bind(all_lexemes.clone())
            .push("::text[]) INTERSECT SELECT unnest(tsvector_to_array(e.content_tsv))) AS matched_lexemes");
    };
    let embedding_error = query_embedding.as_ref().err().cloned();
    if let Ok(embedding) = query_embedding {
        let vec = vector_literal(embedding)?;
        match cap {
            None => {
                qb.push(", vec AS (SELECT id, row_number() OVER (ORDER BY embedding <=> ")
                    .push_bind(vec.clone())
                    .push("::vector) AS rank_vec FROM embeddings WHERE 1=1");
                filters(&mut qb);
                qb.push(" ORDER BY embedding <=> ")
                    .push_bind(vec.clone())
                    .push("::vector LIMIT ")
                    .push_bind(ANY_TERM_LEG_ROWS)
                    .push(")");
            }
            Some(cap) => {
                qb.push(", vec_near AS (SELECT id, source_id, embedding <=> ")
                    .push_bind(vec.clone())
                    .push("::vector AS d FROM embeddings WHERE 1=1");
                filters(&mut qb);
                qb.push(" ORDER BY embedding <=> ")
                    .push_bind(vec.clone())
                    .push("::vector LIMIT ")
                    .push_bind(ANY_TERM_VECTOR_SCAN_ROWS)
                    .push(
                        "), vec AS (SELECT id, row_number() OVER (ORDER BY d) AS rank_vec FROM (
                           SELECT id, d, row_number() OVER (PARTITION BY source_id ORDER BY d) AS in_source FROM vec_near
                         ) n WHERE in_source <= ",
                    )
                    .push_bind(cap)
                    .push(" ORDER BY d LIMIT ")
                    .push_bind(ANY_TERM_LEG_ROWS)
                    .push(")");
            }
        }
        qb.push(format!(
            ", combined AS (SELECT COALESCE(f.id, v.id) AS id,
               COALESCE(1.0 / ({RRF_K} + f.rank_fts), 0) * "
        ))
        .push_bind(js_number(1.0 - options.alpha))
        .push("::numeric")
        .push(format!(" + COALESCE(1.0 / ({RRF_K} + v.rank_vec), 0) * "))
        .push_bind(js_number(options.alpha))
        .push("::numeric")
        .push(" AS rrf_score FROM fts f FULL OUTER JOIN vec v ON f.id = v.id) ");
        push_cap_open(&mut qb, cap);
        qb.push("SELECT 1 - (e.embedding <=> ")
            .push_bind(vec)
            .push(concat!(
                "::vector) AS cosine, c.rrf_score * ",
                freshness!("e"),
                " AS score, "
            ));
        columns(&mut qb);
        qb.push(" FROM combined c JOIN embeddings e ON e.id = c.id");
    } else {
        qb.push(" ");
        push_cap_open(&mut qb, cap);
        qb.push(format!(
            concat!(
                "SELECT NULL::float8 AS cosine, (1.0 / ({} + f.rank_fts)) * ",
                freshness!("e"),
                " AS score, "
            ),
            RRF_K
        ));
        columns(&mut qb);
        qb.push(" FROM fts f JOIN embeddings e ON e.id = f.id");
    }
    push_cap_close(&mut qb, cap, limit);

    let mut tx = db.begin().await?;
    filtered_vector_scan(&mut tx, "embeddings", options.timeout).await?;
    let rows = qb.build().fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let mut candidates = Vec::with_capacity(rows.len());
    for row in &rows {
        let cosine: Option<f64> = row.try_get("cosine")?;
        let matched: Option<Vec<String>> = row.try_get("matched_lexemes")?;
        let result = result_from_row(row, cosine.filter(|c| !c.is_nan()).unwrap_or(0.0), true)?;
        candidates.push(AnyTermCandidate {
            result,
            cosine: cosine.filter(|c| c.is_finite()),
            matched_lexemes: matched.unwrap_or_default(),
        });
    }
    Ok(AnyTermSearch {
        candidates,
        query_lexemes: all_lexemes,
        keyword_lexemes,
        embedding_error,
    })
}

/// `capResult`'s opening: the scored rows go into a subquery.
fn push_cap_open(qb: &mut QueryBuilder<Postgres>, cap: Option<i64>) {
    qb.push(if cap.is_none() {
        "SELECT * FROM ("
    } else {
        "SELECT * FROM (SELECT s.*, row_number() OVER (PARTITION BY s.source_id ORDER BY s.score DESC) AS in_source FROM ("
    });
}

/// `capResult`'s close: best first, at most `cap` rows of a source.
fn push_cap_close(qb: &mut QueryBuilder<Postgres>, cap: Option<i64>, limit: i64) {
    match cap {
        None => {
            qb.push(") s ORDER BY score DESC LIMIT ").push_bind(limit);
        }
        Some(cap) => {
            qb.push(") s) t WHERE in_source <= ")
                .push_bind(cap)
                .push(" ORDER BY score DESC LIMIT ")
                .push_bind(limit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn keyword_lexemes_digits_then_length_then_code_units() {
        let got = keyword_leg_lexemes(&s(&[
            "cost", "websit", "inv2024", "cost", "ab", "aa", "zz9",
        ]));
        assert_eq!(got, s(&["inv2024", "zz9", "websit", "cost", "aa", "ab"]));
        let many: Vec<String> = (0..30).map(|i| format!("w{i:02}x")).collect();
        assert_eq!(keyword_leg_lexemes(&many).len(), MAX_KEYWORD_LEXEMES);
        // Length counts code points, ties compare UTF-16 units ('\u{e9}' < '\u{1f600}').
        assert_eq!(
            keyword_leg_lexemes(&s(&["\u{1f600}", "\u{e9}", "ab"])),
            s(&["ab", "\u{e9}", "\u{1f600}"])
        );
    }

    #[test]
    fn vector_literal_validates_like_node() {
        assert_eq!(vector_literal(&[0.5, -1.0, 0.25]).unwrap(), "[0.5,-1,0.25]");
        assert!(vector_literal(&[]).is_err());
        assert!(vector_literal(&[f64::NAN]).is_err());
        assert!(vector_literal(&[f64::INFINITY]).is_err());
    }

    #[test]
    fn js_round_rounds_half_up() {
        assert_eq!(js_round(2.5), 3);
        assert_eq!(js_round(2.49), 2);
        assert_eq!(js_round(f64::NAN), 0);
    }
}
