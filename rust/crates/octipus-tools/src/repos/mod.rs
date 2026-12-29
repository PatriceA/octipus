//! The repo registry's scanner (src/core/repos): repository discovery under
//! the workspace roots, manifest parsing, the derived dependency graph and
//! the tree-sitter symbol index. Pure apart from the filesystem and `git`;
//! persistence lives with its callers.

pub mod graph;
pub mod java;
pub mod manifests;
pub mod scanner;
pub mod symbol_reader;
pub mod symbols;

pub use graph::{
    Edge, GraphNode, build_repo_edges, dependencies_of, dependents_of, find_ambiguous_packages,
};
pub use manifests::Dependency;
pub use scanner::{RepoScan, find_repo_roots, scan_roots};
pub use symbols::index_repo_symbols;

/// `redactRemoteUrl`: the userinfo of a URL (`https://user:token@host/…`)
/// dropped; scp-like remotes (`user@host:path`) carry no secret and stay.
#[must_use]
pub fn redact_remote_url(url: Option<&str>) -> Option<String> {
    let url = url.filter(|u| !u.is_empty())?;
    // `^([a-z][a-z0-9+.-]*:\/\/)[^/]*@` (case-insensitive).
    let Some(scheme_end) = url.find("://") else {
        return Some(url.to_owned());
    };
    let scheme = &url[..scheme_end];
    let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    let rest = &url[scheme_end + 3..];
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
    Some(match authority.rfind('@') {
        Some(at) if valid => format!("{}{}", &url[..scheme_end + 3], &rest[at + 1..]),
        _ => url.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn redacts_userinfo_only() {
        use super::redact_remote_url as r;
        assert_eq!(
            r(Some("https://u:t@github.com/a/b.git")).as_deref(),
            Some("https://github.com/a/b.git")
        );
        assert_eq!(
            r(Some("git@github.com:a/b.git")).as_deref(),
            Some("git@github.com:a/b.git")
        );
        assert_eq!(r(Some("")), None);
        assert_eq!(r(None), None);
    }
}
