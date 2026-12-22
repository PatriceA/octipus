//! The tool definitions, read from `contract/mcp-tools.json`.
//!
//! The contract was captured from the Node server's own `tools/list`, so
//! names, descriptions and input schemas are byte-for-byte what clients saw
//! from `mcp-server/`. Each tool keeps the module/capability gate that hides
//! it and a validator for its input schema (the Node SDK checked arguments
//! with Zod before a handler ran).

use std::sync::Arc;

use jsonschema::Validator;
use rmcp::model::Tool;
use serde_json::Value;

const CONTRACT: &str = include_str!("../../../../contract/mcp-tools.json");

/// One tool with its gate and argument validator.
pub struct Entry {
    pub tool: Tool,
    /// Modules that must all be on (docs/MODULES.md).
    pub modules: Vec<String>,
    /// Capabilities that must all be configured.
    pub capabilities: Vec<String>,
    validator: Validator,
}

impl Entry {
    /// The validation failure message, or `None` when `args` fit the schema.
    pub fn invalid(&self, args: &Value) -> Option<String> {
        let errors: Vec<String> = self
            .validator
            .iter_errors(args)
            .map(|e| {
                let path = e.instance_path().to_string();
                if path.is_empty() {
                    e.to_string()
                } else {
                    format!("{path}: {e}")
                }
            })
            .collect();
        (!errors.is_empty()).then(|| errors.join("; "))
    }
}

/// The full toolset (contract order: by name) and the compact one.
pub struct Catalog {
    pub full: Vec<Entry>,
    pub compact: Vec<Entry>,
}

impl Catalog {
    pub fn full_entry(&self, name: &str) -> Option<&Entry> {
        self.full.iter().find(|e| e.tool.name == name)
    }

    pub fn compact_entry(&self, name: &str) -> Option<&Entry> {
        self.compact.iter().find(|e| e.tool.name == name)
    }
}

fn names(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn entry(value: &Value) -> Result<Entry, String> {
    let name = value.get("name").and_then(Value::as_str).unwrap_or("?");
    let schema = value
        .get("inputSchema")
        .ok_or_else(|| format!("tool {name}: no inputSchema"))?;
    // Zod's `.url()` (the only format in the contract) is `new URL(value)`:
    // WHATWG parsing, which accepts what RFC 3986 `uri` refuses (a space).
    let validator = jsonschema::options()
        .with_format("uri", |s: &str| reqwest::Url::parse(s).is_ok())
        .build(schema)
        .map_err(|e| format!("tool {name}: {e}"))?;
    let tool = Tool::new(
        name.to_owned(),
        value
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Arc::new(
            schema
                .as_object()
                .cloned()
                .ok_or_else(|| format!("tool {name}: inputSchema is not an object"))?,
        ),
    );
    let gating = value.get("gating");
    Ok(Entry {
        tool,
        modules: names(gating.and_then(|g| g.get("modules"))),
        capabilities: names(gating.and_then(|g| g.get("capabilities"))),
        validator,
    })
}

/// Parse the embedded contract.
pub fn load() -> Result<Catalog, String> {
    let contract: Value =
        serde_json::from_str(CONTRACT).map_err(|e| format!("contract/mcp-tools.json: {e}"))?;
    let list = |key: &str, section: Option<&Value>| -> Result<Vec<Entry>, String> {
        section
            .and_then(Value::as_array)
            .ok_or_else(|| format!("contract/mcp-tools.json: no {key}"))?
            .iter()
            .map(entry)
            .collect()
    };
    Ok(Catalog {
        full: list("tools", contract.get("tools"))?,
        compact: list("toolsets.compact", contract.pointer("/toolsets/compact"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_loads_with_every_tool_and_gate() {
        let catalog = load().expect("contract parses");
        assert_eq!(catalog.full.len(), 88);
        assert_eq!(catalog.compact.len(), 3);
        let speak = catalog.full_entry("octipus_speak").expect("speak listed");
        assert_eq!(speak.modules, ["voice"]);
        assert_eq!(speak.capabilities, ["speak"]);
        assert!(
            catalog
                .full_entry("octipus_health")
                .expect("health")
                .modules
                .is_empty()
        );
    }

    #[test]
    fn arguments_are_checked_against_the_schema() {
        let catalog = load().expect("contract parses");
        let draw = catalog
            .full_entry("octipus_generate_image")
            .expect("listed");
        assert!(
            draw.invalid(&serde_json::json!({ "prompt": "a cat", "n": 1 }))
                .is_none()
        );
        assert!(
            draw.invalid(&serde_json::json!({ "prompt": "a cat", "n": 9 }))
                .is_some()
        );
        assert!(draw.invalid(&serde_json::json!({})).is_some());
    }
}
