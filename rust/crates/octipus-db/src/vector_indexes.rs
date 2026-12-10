//! HNSW for the dimensionless embedding columns, once their rows allow one:
//! `ensureVectorIndexes` (src/db/vector-indexes.ts), the cron runner's daily
//! "vector index ensure" sweep.
//!
//! Per column:
//!
//! - a valid HNSW index already      → [`Outcome::Exists`]
//! - no rows                         → [`Outcome::Empty`], wait for data
//! - one dimension across the rows   → pin `vector(N)`, build the index ([`Outcome::Created`])
//! - several dimensions              → [`Outcome::Drift`]: warn and leave it
//!
//! One instance runs it at a time, Rust or Node, through the same `kv_store`
//! claim (`db:vector-index-ensure`). The build is `CONCURRENTLY`; the pin is a
//! one-time table rewrite that drops and recreates the views reading the
//! column (`memories_active`) in one transaction.
//!
//! Node additionally caches which tables have an HNSW index for five minutes
//! and forgets it after a build; Rust's search reads it per query
//! (`octipus_rag::search`), so there is nothing to forget here.

use sqlx::{AssertSqlSafe, PgPool};

use crate::kv;

/// What happened to one table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Exists,
    Created,
    Empty,
    Drift,
}

impl Outcome {
    /// Node's `VectorIndexOutcome` string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exists => "exists",
            Self::Created => "created",
            Self::Empty => "empty",
            Self::Drift => "drift",
        }
    }
}

struct Target {
    table: &'static str,
    column: &'static str,
    index: &'static str,
}

/// Fixed identifiers, interpolated into DDL — never user input.
const TARGETS: [Target; 2] = [
    Target {
        table: "embeddings",
        column: "embedding",
        index: "embeddings_vector_idx",
    },
    Target {
        table: "memories",
        column: "embedding",
        index: "memories_embedding_idx",
    },
];

pub const CLAIM_KEY: &str = "db:vector-index-ensure";
/// Long enough for a large build; a crashed holder's claim lapses after it.
const CLAIM_TTL_SECS: i64 = 3600;

/// What happened per table (`embeddings`, `memories`), or `None` when there
/// was nothing to do here: no pgvector, or another instance holds the claim.
///
/// # Errors
/// The database error; the claim is released either way.
pub async fn ensure_vector_indexes(
    db: &PgPool,
) -> Result<Option<Vec<(&'static str, Outcome)>>, sqlx::Error> {
    let has_vector: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM pg_extension WHERE extname = 'vector'")
            .fetch_optional(db)
            .await?;
    if has_vector.is_none() {
        tracing::debug!("pgvector not installed — no vector indexes to ensure");
        return Ok(None);
    }
    let claimant = uuid::Uuid::new_v4().to_string();
    if !kv::set_if_absent(db, CLAIM_KEY, &claimant, CLAIM_TTL_SECS).await? {
        tracing::debug!("Vector index ensure already running on another instance");
        return Ok(None);
    }
    let mut outcomes = Vec::with_capacity(TARGETS.len());
    let mut result = Ok(());
    for t in &TARGETS {
        match ensure_one(db, t).await {
            Ok(o) => outcomes.push((t.table, o)),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    // Release only our own claim: one that lapsed may have been taken since.
    if kv::get(db, CLAIM_KEY).await?.as_deref() == Some(claimant.as_str()) {
        kv::delete(db, CLAIM_KEY).await?;
    }
    result.map(|()| Some(outcomes))
}

async fn ensure_one(db: &PgPool, t: &Target) -> Result<Outcome, sqlx::Error> {
    let indexes: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, i.indisvalid
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_am am ON am.oid = c.relam
          WHERE i.indrelid = $1::regclass AND am.amname = 'hnsw'",
    )
    .bind(t.table)
    .fetch_all(db)
    .await?;
    if indexes.iter().any(|(_, valid)| *valid) {
        return Ok(Outcome::Exists);
    }
    // An interrupted CONCURRENTLY build leaves an INVALID index behind, which
    // IF NOT EXISTS would then mistake for the real one.
    for (name, _) in &indexes {
        tracing::warn!(
            table = t.table,
            index = %name,
            "Dropping an invalid HNSW index left by an interrupted build"
        );
        sqlx::raw_sql(AssertSqlSafe(format!(
            "DROP INDEX IF EXISTS \"{}\"",
            name.replace('"', "\"\"")
        )))
        .execute(db)
        .await?;
    }

    // atttypmod is the pinned dimension, or -1 for a dimensionless column.
    let pinned: Option<i32> = sqlx::query_scalar(
        "SELECT atttypmod FROM pg_attribute WHERE attrelid = $1::regclass AND attname = $2",
    )
    .bind(t.table)
    .bind(t.column)
    .fetch_optional(db)
    .await?;
    if pinned.unwrap_or(-1) <= 0 {
        let (n, dims, dim): (i32, i32, Option<i32>) = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT count(*)::int, count(DISTINCT vector_dims({c}))::int, min(vector_dims({c}))::int
               FROM {tb} WHERE {c} IS NOT NULL",
            c = t.column,
            tb = t.table
        )))
        .fetch_one(db)
        .await?;
        if n == 0 {
            return Ok(Outcome::Empty);
        }
        if dims > 1 {
            tracing::warn!(
                table = t.table,
                distinct_dimensions = dims,
                rows = n,
                "Embedding dimension drift — HNSW skipped. Run `npx tsx scripts/check-embedding-drift.ts` for the breakdown"
            );
            return Ok(Outcome::Drift);
        }
        let dim = dim.unwrap_or_default();
        tracing::info!(
            table = t.table,
            dim,
            rows = n,
            "Pinning the embedding column dimension (one-time table rewrite)"
        );
        pin_dimension(db, t, dim).await?;
    }

    tracing::info!(
        table = t.table,
        index = t.index,
        "Building the HNSW index for vector search"
    );
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} USING hnsw ({} vector_cosine_ops)",
        t.index, t.table, t.column
    )))
    .execute(db)
    .await?;
    Ok(Outcome::Created)
}

/// `ALTER COLUMN … TYPE` refuses a column a view reads (`memories_active`,
/// migration 0053), so the views over the column are dropped and recreated
/// from their own definitions around it, in one transaction.
async fn pin_dimension(db: &PgPool, t: &Target, dim: i32) -> Result<(), sqlx::Error> {
    let views: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT v.oid::regclass::text, pg_get_viewdef(v.oid)
           FROM pg_depend d
           JOIN pg_rewrite r ON r.oid = d.objid
           JOIN pg_class v ON v.oid = r.ev_class
          WHERE d.classid = 'pg_rewrite'::regclass
            AND d.refobjid = $1::regclass
            AND d.refobjsubid = (SELECT attnum FROM pg_attribute WHERE attrelid = $1::regclass AND attname = $2)
            AND v.relkind = 'v'",
    )
    .bind(t.table)
    .bind(t.column)
    .fetch_all(db)
    .await?;
    let mut tx = db.begin().await?;
    for (name, _) in &views {
        sqlx::raw_sql(AssertSqlSafe(format!("DROP VIEW {name}")))
            .execute(&mut *tx)
            .await?;
    }
    sqlx::raw_sql(AssertSqlSafe(format!(
        "ALTER TABLE {tb} ALTER COLUMN {c} TYPE vector({dim}) USING {c}::vector({dim})",
        tb = t.table,
        c = t.column
    )))
    .execute(&mut *tx)
    .await?;
    for (name, def) in &views {
        sqlx::raw_sql(AssertSqlSafe(format!("CREATE VIEW {name} AS {def}")))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}
