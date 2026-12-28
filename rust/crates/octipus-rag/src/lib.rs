//! Knowledge retrieval for the Rust backend: the knowledge scopes
//! (src/core/rag/knowledge-scope.ts) and the searches over `embeddings`
//! (src/core/rag/embeddings.ts): vector-only, full-text (BM25 via
//! `ts_rank_cd`), the hybrid of both fused by Reciprocal Rank Fusion, and the
//! any-term hybrid recall runs. Ranking happens in SQL; the statements are
//! Node's, so a fixed corpus ranks the same in both backends
//! (`tests/rag_parity.rs`).
//!
//! Embedding a query is the caller's job (the model client): the searches
//! take the query vector, or its absence, which selects Node's keyword-only
//! fallback. Not wired to routes yet.
//!
//! Writing: the chunkers (`chunker`) and indexing (`index`): Node's
//! chunk boundaries and stored rows (`tests/rag_index_parity.rs`).

mod chunker;
#[cfg(test)]
mod hostile;
mod index;
mod scope;
mod search;

pub use chunker::{
    CODE_NOT_INDEXED_MESSAGE, SOFT_MAX_CHARS, StructuralChunk, chunk_markdown, chunk_text,
    is_code_file, looks_like_markdown, split_paragraphs,
};
pub use index::{
    ABSTRACT_SYSTEM_PROMPT, AncestorHeading, EmbeddingModel, IndexRequest, Indexed, KnowledgeOwner,
    Structural, ancestor_headings, delete_by_source, embed_prefix_tag, generate_abstracts,
    has_readable_rows, index_text, is_outdated, sha256_hex, store,
};

pub use scope::{
    GuestKnowledge, KnowledgeScope, LINKED_ENTITIES, PRODUCT_DOCS_SOURCE, link_rule, posix_join,
    push_scope_predicate, slugify, workspace_rule,
};
pub use search::{
    AnyTermCandidate, AnyTermOptions, AnyTermSearch, MAX_KEYWORD_LEXEMES, SearchResult,
    SearchScope, filtered_vector_scan, fts_search, hybrid_search, hybrid_search_any_term,
    keyword_leg_lexemes, query_lexemes, record_access, vector_search,
};

/// A failed search.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// Node's `validateVector`: empty, or a component that is not finite.
    #[error("invalid query vector: {0}")]
    InvalidVector(&'static str),
    /// `CodeFileNotIndexableError`: purpose `code`, raw code is never indexed.
    #[error("Refusing to index raw code file \"{0}\". {msg}", msg = chunker::CODE_NOT_INDEXED_MESSAGE)]
    CodeFileNotIndexable(String),
    /// Every chunk of an `index_text` failed; Node's message, with the first failure.
    #[error("{0}")]
    IndexFailed(String),
}
