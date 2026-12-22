//! Cross-repo dependency graph (src/core/repos/graph.ts): edges are derived
//! from manifests, a consumer's dependency naming a provider's package.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::manifests::Dependency;

/// `RepoGraphNode`.
#[derive(Clone, Debug)]
pub struct GraphNode {
    pub id: String,
    pub name: String,
    pub package_name: Option<String>,
    pub dependencies: Vec<Dependency>,
}

/// `RepoEdge`: `from` depends on `to` through package `via`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub via: String,
    pub version: String,
}

/// PEP 503: case-insensitive, `-_.` runs equivalent.
fn normalize_python(name: &str) -> String {
    let mut out = String::new();
    let mut in_sep = false;
    for c in name.to_lowercase().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !in_sep {
                out.push('-');
            }
            in_sep = true;
        } else {
            out.push(c);
            in_sep = false;
        }
    }
    out
}

type Providers<'a> = HashMap<String, HashSet<&'a str>>;

fn providers(nodes: &[GraphNode]) -> (Providers<'_>, Providers<'_>) {
    let mut exact: HashMap<String, HashSet<&str>> = HashMap::new();
    let mut python: HashMap<String, HashSet<&str>> = HashMap::new();
    for n in nodes {
        let Some(p) = &n.package_name else { continue };
        exact.entry(p.clone()).or_default().insert(&n.id);
        python.entry(normalize_python(p)).or_default().insert(&n.id);
    }
    (exact, python)
}

/// `findAmbiguousPackages`: package keys more than one repo provides, sorted.
#[must_use]
pub fn find_ambiguous_packages(nodes: &[GraphNode]) -> Vec<String> {
    let (exact, python) = providers(nodes);
    let mut out = BTreeSet::new();
    for (k, v) in exact.into_iter().chain(python) {
        if v.len() > 1 {
            out.insert(k);
        }
    }
    // JS `sort()`: UTF-16 order.
    let mut out: Vec<String> = out.into_iter().collect();
    out.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    out
}

/// `buildRepoEdges`: ambiguous packages stay unlinked; one edge per pair.
#[must_use]
pub fn build_repo_edges(nodes: &[GraphNode]) -> Vec<Edge> {
    let (exact, python) = providers(nodes);
    let unique = |set: Option<&HashSet<&str>>| -> Option<String> {
        let set = set?;
        (set.len() == 1)
            .then(|| set.iter().next().map(|s| (*s).to_owned()))
            .flatten()
    };
    let mut edges = Vec::new();
    for node in nodes {
        let mut seen = HashSet::new();
        for dep in &node.dependencies {
            let provider = if dep.manifest == "pyproject.toml" {
                unique(python.get(&normalize_python(&dep.name)))
            } else {
                unique(exact.get(&dep.name))
            };
            let Some(provider) = provider else { continue };
            if provider == node.id || !seen.insert(provider.clone()) {
                continue;
            }
            edges.push(Edge {
                from: node.id.clone(),
                to: provider,
                via: dep.name.clone(),
                version: dep.version.clone(),
            });
        }
    }
    edges
}

/// `dependentsOf`: repos that depend on `id`, in node order.
#[must_use]
pub fn dependents_of<'a>(id: &str, nodes: &'a [GraphNode], edges: &[Edge]) -> Vec<&'a GraphNode> {
    let ids: HashSet<&str> = edges
        .iter()
        .filter(|e| e.to == id)
        .map(|e| e.from.as_str())
        .collect();
    nodes
        .iter()
        .filter(|n| ids.contains(n.id.as_str()))
        .collect()
}

/// `dependenciesOf`: registry repos `id` depends on, in node order.
#[must_use]
pub fn dependencies_of<'a>(id: &str, nodes: &'a [GraphNode], edges: &[Edge]) -> Vec<&'a GraphNode> {
    let ids: HashSet<&str> = edges
        .iter()
        .filter(|e| e.from == id)
        .map(|e| e.to.as_str())
        .collect();
    nodes
        .iter()
        .filter(|n| ids.contains(n.id.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, pkg: Option<&str>, deps: &[(&str, &str)]) -> GraphNode {
        GraphNode {
            id: id.into(),
            name: id.into(),
            package_name: pkg.map(Into::into),
            dependencies: deps
                .iter()
                .map(|(n, m)| Dependency {
                    name: (*n).into(),
                    version: "1".into(),
                    manifest: (*m).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn edges_skip_ambiguous_and_self() {
        let nodes = [
            node("a", Some("lib"), &[("lib", "package.json")]),
            node(
                "b",
                None,
                &[("lib", "package.json"), ("Py_Pkg", "pyproject.toml")],
            ),
            node("c", Some("py.pkg"), &[]),
            node("d", Some("dup"), &[]),
            node("e", Some("dup"), &[]),
        ];
        let edges = build_repo_edges(&nodes);
        assert_eq!(edges.len(), 2);
        assert_eq!((edges[0].from.as_str(), edges[0].to.as_str()), ("b", "a"));
        assert_eq!(edges[1].to, "c");
        assert_eq!(find_ambiguous_packages(&nodes), ["dup"]);
        assert_eq!(dependents_of("a", &nodes, &edges).len(), 1);
    }
}
