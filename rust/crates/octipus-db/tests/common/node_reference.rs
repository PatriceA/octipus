//! Where the parity tests find the Node reference: the frozen worktree
//! `conformance/scripts/node-reference.sh` materialises (env
//! `OCTIPUS_NODE_REFERENCE`, default `<repo>/conformance/node-reference`).
//! Node source, `node_modules`, `scripts/md-loader.mjs`, `mcp-server/dist` and
//! the TypeScript peers run from there, never from the product tree; fixture
//! paths (contract/, conformance/baseline, Rust fixtures) stay on the repo.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Root of the Node reference.
pub fn node_reference() -> PathBuf {
    std::env::var_os("OCTIPUS_NODE_REFERENCE")
        .map_or_else(|| repo().join("conformance/node-reference"), PathBuf::from)
}

/// `path` inside the repository at the same place in the Node reference, so a
/// TypeScript peer imports the reference's `src/` and dependencies; any other
/// path is returned unchanged.
pub fn in_node_reference(path: &Path) -> PathBuf {
    let canon = |p: &Path| p.canonicalize().ok();
    let Some(full) = path
        .parent()
        .and_then(canon)
        .zip(path.file_name())
        .map(|(dir, name)| dir.join(name))
    else {
        return path.to_path_buf();
    };
    if canon(&node_reference()).is_some_and(|r| full.starts_with(r)) {
        return full;
    }
    match canon(&repo()).and_then(|repo| full.strip_prefix(repo).ok().map(Path::to_path_buf)) {
        Some(rel) => node_reference().join(rel),
        None => path.to_path_buf(),
    }
}
