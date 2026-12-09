//! Postgres access for the Octipus Rust backend: the connection pool, the
//! migration runner over the existing Drizzle migrations
//! (`src/db/migrations`, owned by the Node side until phase 7 of
//! docs/plans/rust-port-plan.md), the `kv_store` / `kv_queue` / `LISTEN`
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
    MigrateError, MigrateReport, Migration, migrate, migrate_waiting, read_migrations,
};
pub use pool::{PoolError, connect};
