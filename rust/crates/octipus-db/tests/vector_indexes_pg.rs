//! `ensure_vector_indexes` against Node's `ensureVectorIndexes`: on the same
//! migrated database and rows it must report the same outcomes and make the
//! same changes to index definitions, pinned dimensions and views (saved
//! answers). Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

use common::{Pg, repo_root};
use octipus_db::kv;
use octipus_db::vector_indexes::{CLAIM_KEY, Outcome, ensure_vector_indexes};
use serde_json::{Value, json};
use sqlx::PgPool;

const USER: &str = "11111111-1111-4111-8111-111111111111";

async fn migrate(url: &str) -> PgPool {
    let pool = PgPool::connect(url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'vec', false)")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn insert_embedding(db: &PgPool, n: u32, vec: &str) {
    sqlx::query(
        "INSERT INTO embeddings (id, source_id, content, embedding, model, purpose, content_sha256, embedding_version)
         VALUES (gen_random_uuid(), gen_random_uuid(), 'fixture', $1::vector, 'test', 'document', md5($2), 'test/3')",
    )
    .bind(vec)
    .bind(n.to_string())
    .execute(db)
    .await
    .unwrap();
}

async fn insert_memory(db: &PgPool, vec: &str) {
    sqlx::query(
        "INSERT INTO memories (user_id, fact_type, content, embedding, embedding_version)
         VALUES ($1::uuid, 'preference', 'fixture', $2::vector, 'test/n')",
    )
    .bind(USER)
    .bind(vec)
    .execute(db)
    .await
    .unwrap();
}

/// Index definitions, pinned dimensions and the views over the columns.
async fn schema(db: &PgPool) -> Value {
    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname::text, indexdef FROM pg_indexes
          WHERE tablename IN ('embeddings', 'memories') ORDER BY indexname",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let valid: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
          WHERE i.indrelid IN ('embeddings'::regclass, 'memories'::regclass) ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let dims: Vec<(String, i32)> = sqlx::query_as(
        "SELECT attrelid::regclass::text, atttypmod FROM pg_attribute
          WHERE attrelid IN ('embeddings'::regclass, 'memories'::regclass) AND attname = 'embedding' ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let views: Vec<(String, String)> = sqlx::query_as(
        "SELECT viewname::text, definition FROM pg_views WHERE schemaname = 'public' ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    json!({ "indexes": indexes, "valid": valid, "dims": dims, "views": views })
}

/// What a step changed in the schema: per part, the entries it added and removed.
/// Only this is saved, so a later migration does not change the answers.
fn changes(before: &Value, after: &Value) -> Value {
    let missing_in = |other: &Value, all: &Value| -> Value {
        let other = other.as_array().unwrap();
        all.as_array()
            .unwrap()
            .iter()
            .filter(|x| !other.contains(x))
            .cloned()
            .collect()
    };
    before
        .as_object()
        .unwrap()
        .iter()
        .map(|(part, old)| {
            let new = &after[part];
            let change = json!({ "added": missing_in(old, new), "removed": missing_in(new, old) });
            (part.clone(), change)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

async fn rust_ensure(db: &PgPool) -> Value {
    match ensure_vector_indexes(db).await.unwrap() {
        None => Value::Null,
        Some(o) => o
            .into_iter()
            .map(|(t, o)| (t.to_owned(), Value::from(o.as_str())))
            .collect::<serde_json::Map<_, _>>()
            .into(),
    }
}

/// Runs the crate once: its outcome and what it changed.
async fn rust_step(db: &PgPool) -> Value {
    let before = schema(db).await;
    let result = rust_ensure(db).await;
    json!({ "result": result, "changes": changes(&before, &schema(db).await) })
}

/// Empty, then `embeddings` pinned and indexed while `memories` drifts, then
/// a second pass, then both once the memories agree (the memories view
/// survives the pin). Every step must give Node's outcome and changes.
#[tokio::test]
async fn rust_matches_node_on_a_migrated_database() {
    let pg = Pg::start();
    let db = migrate(&pg.url).await;
    let want = saved::saved("vector-indexes", "steps");

    let empty = json!({"embeddings": "empty", "memories": "empty"});
    assert_eq!(want[0]["result"], empty);
    assert_eq!(rust_step(&db).await, want[0], "empty");

    insert_embedding(&db, 1, "[0.1,0.2,0.3]").await;
    insert_embedding(&db, 2, "[0.3,0.2,0.1]").await;
    insert_memory(&db, "[0.1,0.2,0.3]").await;
    insert_memory(&db, "[0.1,0.2]").await;
    let built = json!({"embeddings": "created", "memories": "drift"});
    assert_eq!(want[1]["result"], built);
    assert_eq!(rust_step(&db).await, want[1], "built");
    assert!(
        want[1]["changes"]["indexes"]["added"]
            .to_string()
            .contains("embeddings_vector_idx"),
        "{}",
        want[1]
    );

    let again = json!({"embeddings": "exists", "memories": "drift"});
    assert_eq!(want[2]["result"], again);
    assert_eq!(rust_step(&db).await, want[2], "again");

    sqlx::query("DELETE FROM memories WHERE vector_dims(embedding) = 2")
        .execute(&db)
        .await
        .unwrap();
    let both = json!({"embeddings": "exists", "memories": "created"});
    assert_eq!(want[3]["result"], both);
    assert_eq!(rust_step(&db).await, want[3], "both");
    db.close().await;
}

/// Claim held by another instance: a no-op that leaves the claim alone; an
/// invalid HNSW index left by an interrupted build is dropped and rebuilt.
#[tokio::test]
async fn claim_and_invalid_index() {
    let pg = Pg::start();
    let db = migrate(&pg.url).await;
    insert_embedding(&db, 1, "[0.1,0.2,0.3]").await;

    assert!(
        kv::set_if_absent(&db, CLAIM_KEY, "other", 60)
            .await
            .unwrap()
    );
    assert_eq!(ensure_vector_indexes(&db).await.unwrap(), None);
    assert_eq!(
        kv::get(&db, CLAIM_KEY).await.unwrap().as_deref(),
        Some("other")
    );
    kv::delete(&db, CLAIM_KEY).await.unwrap();

    let first = ensure_vector_indexes(&db).await.unwrap().unwrap();
    assert_eq!(first[0], ("embeddings", Outcome::Created));
    assert_eq!(
        kv::get(&db, CLAIM_KEY).await.unwrap(),
        None,
        "claim released"
    );

    // Simulate an interrupted CONCURRENTLY build.
    sqlx::query(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'embeddings_vector_idx'::regclass",
    )
    .execute(&db)
    .await
    .unwrap();
    let again = ensure_vector_indexes(&db).await.unwrap().unwrap();
    assert_eq!(again[0], ("embeddings", Outcome::Created));
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'embeddings_vector_idx'::regclass",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(valid);
    db.close().await;
}

/// No extension means no attempt to claim or inspect application tables.
#[tokio::test]
async fn missing_pgvector_skips_before_accessing_application_tables() {
    let pg = Pg::start();
    let db = PgPool::connect(&pg.url).await.unwrap();
    let installed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector')")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!installed, "fresh database must not install pgvector");
    assert_eq!(ensure_vector_indexes(&db).await.unwrap(), None);
    db.close().await;
}

/// A failed DDL operation must not hold the shared claim for its hour TTL.
/// Restoring the missing table lets the very next call recover.
#[tokio::test]
async fn database_error_releases_claim_and_next_call_recovers() {
    let pg = Pg::start();
    let db = migrate(&pg.url).await;
    sqlx::query("ALTER TABLE embeddings RENAME TO embeddings_unavailable")
        .execute(&db)
        .await
        .unwrap();
    let error = ensure_vector_indexes(&db).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42P01")
    );
    assert_eq!(kv::get(&db, CLAIM_KEY).await.unwrap(), None);
    sqlx::query("ALTER TABLE embeddings_unavailable RENAME TO embeddings")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        rust_ensure(&db).await,
        json!({"embeddings": "empty", "memories": "empty"})
    );
    db.close().await;
}

/// Minimum dimension, pinned empty column and rejected NULL memories change
/// the schema as Node did. Timings are observations, never flaky pass criteria.
#[tokio::test]
async fn minimum_dimension_invalid_null_and_pinned_empty_match_node() {
    let pg = Pg::start();
    let db = migrate(&pg.url).await;
    let error = sqlx::query(
        "INSERT INTO memories (user_id, fact_type, content) VALUES ($1::uuid, 'preference', 'no vector')",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23502")
    );
    assert_eq!(
        rust_ensure(&db).await,
        json!({"embeddings": "empty", "memories": "empty"})
    );
    insert_embedding(&db, 1, "[1]").await;
    let started = std::time::Instant::now();
    assert_eq!(
        rust_step(&db).await,
        saved::saved("vector-indexes", "one dimension")
    );
    eprintln!("one-row HNSW ensure: {:?}", started.elapsed());
    let indexed = schema(&db).await;
    // Drop only the test-owned index: a pinned empty column still gets one.
    sqlx::query("DELETE FROM embeddings")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DROP INDEX embeddings_vector_idx")
        .execute(&db)
        .await
        .unwrap();
    let want = saved::saved("vector-indexes", "pinned and empty");
    assert_eq!(
        want["result"],
        json!({"embeddings": "created", "memories": "empty"})
    );
    assert_eq!(rust_step(&db).await, want);
    assert_eq!(schema(&db).await, indexed);
    db.close().await;
}

/// pgvector accepts vector(2001), but HNSW only accepts up to 2000.
/// Rejecting the build must leave its claim free and its data intact.
#[tokio::test]
async fn hnsw_dimension_limit_preserves_rows_and_releases_claim() {
    let pg = Pg::start();
    let db = migrate(&pg.url).await;
    let vector = format!("[{}]", vec!["1"; 2000].join(","));
    insert_embedding(&db, 1, &vector).await;
    let started = std::time::Instant::now();
    assert_eq!(
        rust_step(&db).await,
        saved::saved("vector-indexes", "2000 dimensions")
    );
    eprintln!("2000-dimension HNSW ensure: {:?}", started.elapsed());

    sqlx::query("CREATE DATABASE oversized_vectors")
        .execute(&db)
        .await
        .unwrap();
    let oversized_url = pg.url.replace("/octipus", "/oversized_vectors");
    let oversized = migrate(&oversized_url).await;
    let vector = format!("[{}]", vec!["1"; 2001].join(","));
    insert_embedding(&oversized, 1, &vector).await;
    let error = ensure_vector_indexes(&oversized).await.unwrap_err();
    assert!(
        error
            .as_database_error()
            .unwrap()
            .message()
            .contains("2000")
    );
    assert_eq!(kv::get(&oversized, CLAIM_KEY).await.unwrap(), None);
    let dimensions: Vec<i32> = sqlx::query_scalar("SELECT vector_dims(embedding) FROM embeddings")
        .fetch_all(&oversized)
        .await
        .unwrap();
    assert_eq!(dimensions, vec![2001]);
    oversized.close().await;
    db.close().await;
}
