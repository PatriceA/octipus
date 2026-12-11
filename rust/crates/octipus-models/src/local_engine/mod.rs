//! The optional local embedding engine (src/capabilities/local-engine,
//! docs/RAG.md → Local embeddings): the pinned llama.cpp release and GGUF
//! models ([`manifest`]), where they live ([`paths`]), verified downloads
//! ([`download`]), the `llama-server` supervisor ([`process`]) and the
//! install job ([`install`]).

pub mod download;
pub mod install;
pub mod manifest;
pub mod paths;
pub mod process;

pub use install::{
    EngineRow, EngineRows, Installer, LOCAL_ENGINE_PROVIDER, LocalEngineError, LocalEngineJob,
    Sources, Stage, extract_archive, probe_engine, row_name,
};
pub use manifest::{EngineVariant, LocalEmbeddingModel, manifest, platform_key};
pub use paths::{ActiveEngine, EnginePaths};
pub use process::{EngineHandle, LocalEngine, LocalEngineStatus, engine_env};
