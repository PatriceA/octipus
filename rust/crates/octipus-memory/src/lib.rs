//! Long-term memory for the Rust backend (src/core/memory): the `memories`
//! repository, turn-start retrieval and its rendered block, the quote-basis
//! checks that keep memory to the owner's own words, the owner-message
//! lookup, and the extractor's gating and response contract.
//!
//! The judge decides and writes what the extractor found, and the daily
//! repair sweep retires expired facts and folds exact duplicates.
//!
//! Embedding text and sending a model call are the caller's (Rust has no
//! embedding client or one-shot model client yet); the functions take a
//! vector, a closure or [`judge::JudgeModels`]. The registry lookups and the
//! owner's time zone are done here.

pub mod background;
pub mod companion_basis;
pub mod extractor;
pub mod judge;
pub mod owner_messages;
pub mod pii;
pub mod quote_basis;
pub mod repair;
pub mod repository;
pub mod retrieval;
mod text;
pub mod timezone;

/// A failed memory operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// A query vector Node's `vectorLiteral` refuses.
    #[error("{0}")]
    InvalidVector(String),
    /// An embedding or judge call that failed under `fail_on_error`.
    #[error("{0}")]
    Model(String),
}
