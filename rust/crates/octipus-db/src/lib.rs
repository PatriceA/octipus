//! Postgres access for the Octipus Rust backend: the connection pool, the
//! migration runner over the plain SQL migrations in
//! `rust/crates/octipus-db/migrations` (Drizzle journal format, see its
//! README), the `kv_store` / `kv_queue` / `LISTEN`
//! storage shared with Node, and the system-data seeds.
//!
//! Query pattern: plain `sqlx::query*` with bound parameters against a
//! `&PgPool`; JSON columns travel as text (`$n::jsonb`, `col::text`). A
//! transaction is `pool.begin()` … `commit()` (dropped = rolled back).
//! Per-table repositories land with the route group that needs them.

pub mod kv;
pub mod migrate;
pub mod pool;
pub mod pubsub;
pub mod queue;
pub mod seed;
pub mod vector_indexes;

pub use migrate::{
    MIGRATIONS_DIR, MigrateError, MigrateReport, Migration, migrate, migrate_waiting,
    read_migrations,
};
pub use pool::{PoolError, connect};
