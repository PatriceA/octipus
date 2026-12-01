//! Long-term memory for the Rust backend (src/core/memory): the `memories`
//! repository, turn-start retrieval and its rendered block, the quote-basis
//! checks that keep memory to the owner's own words, the owner-message
//! lookup, and the extractor's gating and response contract.
//!
//! Embedding text and calling the extraction model are the caller's (model
//! client and registry); the functions take a vector or a closure. The
//! judge, repair sweep and learning review are not ported here. Not wired to
//! routes yet.

pub mod extractor;
pub mod owner_messages;
pub mod pii;
pub mod quote_basis;
pub mod repository;
pub mod retrieval;
mod text;

/// A failed memory operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// A query vector Node's `vectorLiteral` refuses.
    #[error("{0}")]
    InvalidVector(String),
}
