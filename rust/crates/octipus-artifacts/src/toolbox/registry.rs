//! `ToolboxRegistry`'s read side (src/core/artifacts/toolbox/registry.ts):
//! `list`, `search` and `describe`, which `artifacts_toolbox__search`,
//! `artifacts_toolbox__describe` and the validator read.
//!
//! The metadata (descriptions, keywords, params, examples, tips) is
//! `catalog.json`: every `describe(id)` of Node's registry, in its discovery
//! order, exported once from Node. The parity test compares it with Node's
//! live registry while Node exists.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::locale_compare;

/// Every tool's `ToolboxDescription`, in Node's registration order.
static CATALOG: LazyLock<Vec<Map<String, Value>>> = LazyLock::new(|| {
    // Startup data compiled in; the catalog test proves it parses.
    #[allow(clippy::expect_used)]
    serde_json::from_str(include_str!("catalog.json")).expect("toolbox catalog.json parses")
});

fn field<'a>(tool: &'a Map<String, Value>, key: &str) -> &'a str {
    tool.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `ToolboxIndexEntry`.
fn entry(tool: &Map<String, Value>) -> Value {
    json!({
        "id": field(tool, "id"),
        "family": field(tool, "family"),
        "description": field(tool, "description"),
    })
}

fn keywords(tool: &Map<String, Value>) -> impl Iterator<Item = &str> {
    tool.get("keywords")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// The tool's param specs (`tool.params`), in declaration order.
pub(crate) fn params(id: &str) -> Option<&'static Map<String, Value>> {
    CATALOG
        .iter()
        .find(|t| field(t, "id") == id)
        .and_then(|t| t.get("params"))
        .and_then(Value::as_object)
}

/// `list()`: every tool's index entry, by family then id.
#[must_use]
pub fn list() -> Vec<Value> {
    let mut tools: Vec<&Map<String, Value>> = CATALOG.iter().collect();
    tools.sort_by(|a, b| {
        let key = |t: &Map<String, Value>| format!("{}{}", field(t, "family"), field(t, "id"));
        locale_compare(&key(a), &key(b), false)
    });
    tools.into_iter().map(entry).collect()
}

/// `search(query, k)`: tokens matched against id, description and
/// keywords; an id hit scores 3, an exact keyword 2, any hit 1.
#[must_use]
pub fn search(query: &str, k: usize) -> Vec<Value> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return list().into_iter().take(k).collect();
    }
    let mut scored: Vec<(&Map<String, Value>, u32)> = CATALOG
        .iter()
        .filter_map(|tool| {
            let id = field(tool, "id").to_lowercase();
            let haystack = format!(
                "{} {} {}",
                field(tool, "id"),
                field(tool, "description"),
                keywords(tool).collect::<Vec<_>>().join(" ")
            )
            .to_lowercase();
            let score = q
                .split_whitespace()
                .filter(|t| haystack.contains(t))
                .map(|t| {
                    1 + if id.contains(t) { 3 } else { 0 }
                        + if keywords(tool).any(|k| k.to_lowercase() == t) {
                            2
                        } else {
                            0
                        }
                })
                .sum::<u32>();
            (score > 0).then_some((tool, score))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| locale_compare(field(a.0, "id"), field(b.0, "id"), false))
    });
    scored.into_iter().take(k).map(|(t, _)| entry(t)).collect()
}

/// `describe(id)`: the full `ToolboxDescription`, `None` for an unknown id.
#[must_use]
pub fn describe(id: &str) -> Option<Value> {
    CATALOG
        .iter()
        .find(|t| field(t, "id") == id)
        .map(|t| Value::Object(t.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolbox::{TOOLS, family};

    #[test]
    fn catalog_matches_the_dispatch_table() {
        let ids: Vec<(&str, &str)> = CATALOG
            .iter()
            .map(|t| (field(t, "id"), field(t, "family")))
            .collect();
        assert_eq!(ids.len(), TOOLS.len());
        for (id, fam) in ids {
            assert_eq!(
                family(id).map(crate::toolbox::Family::as_str),
                Some(fam),
                "{id}"
            );
        }
    }

    #[test]
    fn search_ranks_id_and_keyword_hits_first() {
        let hits = search("heatmap", 3);
        assert_eq!(hits[0]["id"], "art_widget_heatmap");
        assert!(search("zzz-nothing", 8).is_empty());
        assert_eq!(search("  ", 2).len(), 2);
        assert_eq!(search("", 100), list());
        assert!(describe("art_export_csv").is_some_and(|d| d["params"].is_object()));
        assert!(describe("nope").is_none());
    }
}
