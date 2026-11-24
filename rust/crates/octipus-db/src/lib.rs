//! Postgres access for the Octipus Rust backend: the connection pool and the
//! migration runner over the existing Drizzle migrations
//! (`src/db/migrations`, owned by the Node side until phase 7 of
//! docs/plans/rust-port-plan.md).

pub mod migrate;
pub mod pool;

pub use migrate::{
    MigrateError, MigrateReport, Migration, migrate, migrate_waiting, read_migrations,
};
pub use pool::{PoolError, connect};
