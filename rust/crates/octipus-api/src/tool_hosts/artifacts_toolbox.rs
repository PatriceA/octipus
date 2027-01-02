//! The `artifacts_toolbox` tool group (src/tools/artifacts-toolbox/index.ts):
//! discovery of the artifact toolbox catalogue (list → search → describe →
//! design → validate) over `octipus_artifacts::toolbox`. Read-only; the
//! building blocks it names are only ever named inside an artifact pipeline.

use octipus_artifacts::toolbox::{describe, list, search, validate_pipeline};
use octipus_models::js;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};

use super::route::{schema, string_of};

const ID: &str = "artifacts_toolbox";
const FAMILIES: [&str; 4] = ["collect", "transform", "widget", "export"];
const DESIGN_GUIDE: &str = include_str!("design-guide.md");

const PERMISSIONS: &[Permission] = &[Permission {
    action: "discover",
    description: "Read-only access to the toolbox catalogue (list / search / describe / validate).",
    default_level: Level::Allow,
    dangerous: false,
}];

pub(crate) struct ArtifactsToolbox {
    handlers: Vec<Handler>,
}

impl ArtifactsToolbox {
    pub(crate) fn new() -> Self {
        let h = |name, description, parameters| Handler {
            name,
            description,
            parameters,
            permission_action: "discover",
        };
        let items =
            |d: &str| json!({ "type": "array", "description": d, "items": { "type": "object" } });
        Self {
            handlers: vec![
                h(
                    "list",
                    "List artifact-toolbox tools (collectors, transforms, widgets, exporters) as a compact one-line-per-tool index. Optional `family` filter. Pair with `artifacts_toolbox__describe` to get parameters / examples once you have a candidate id.",
                    schema(
                        &json!({ "family": { "type": "string", "description": "Optional family filter: collect | transform | widget | export.", "enum": FAMILIES } }),
                        &[],
                    ),
                ),
                h(
                    "search",
                    "Search the toolbox by free-form query (substring + keyword match against id + description + keywords). Returns up to `k` ranked entries. Use this before authoring a pipeline so you do not invent tool ids that do not exist.",
                    schema(
                        &json!({
                            "query": { "type": "string", "description": "Free-form query." },
                            "k": { "type": "number", "description": "Max results.", "default": 8 },
                        }),
                        &["query"],
                    ),
                ),
                h(
                    "describe",
                    "Get the full manifest for one toolbox tool: parameter schema, return shape, worked examples, default permission tier, common gotchas. Call after `artifacts_toolbox__search` narrows the candidate down to one.",
                    schema(
                        &json!({ "id": { "type": "string", "description": "Tool id to describe." } }),
                        &["id"],
                    ),
                ),
                h(
                    "design",
                    "Get the house design brief for a hand-authored artifact: the product palette, the type scale, layout rules, and what the artifact host enforces (self-contained, no CDN). Call it BEFORE writing `html_template` or `css` by hand — an artifact built without it comes out looking like a generic default page. Not needed for toolbox-only artifacts (sources + widgets), which render through the shared grid.",
                    schema(&json!({}), &[]),
                ),
                h(
                    "validate",
                    "Dry-run a pipeline spec (sources only in Phase 1) against the registry: checks tool ids exist, required parameters present, types match, source names unique. Returns `{ ok, errors[], warnings[] }`. Call before `create_live_artifact` / `update_live_artifact`.",
                    schema(
                        &json!({
                            "sources": items("Array of `{ name, toolId, params, refreshSeconds? }`."),
                            "transforms": items("Array of `{ name, toolId, inputName, params, position? }`."),
                            "widgets": items("Array of `{ slot, toolId, bind: { paramName: dataBusPath }, params?, position? }`."),
                            "exports": items("Array of `{ exportId, toolId, bind, params? }`."),
                        }),
                        &["sources"],
                    ),
                ),
            ],
        }
    }
}

fn run(name: &str, args: &Map<String, Value>) -> Result<Value, ToolError> {
    let text = |k: &str| {
        args.get(k)
            .map_or_else(String::new, |v| js::trim(&string_of(v)).to_owned())
    };
    let fail = |m: String| Err(ToolError::Failed(m));
    match name {
        "list" => {
            let family = args.get("family").and_then(Value::as_str);
            let tools: Vec<Value> = list()
                .into_iter()
                .filter(|t| family.is_none_or(|f| t["family"] == f))
                .collect();
            Ok(json!({ "tools": tools }))
        }
        "search" => {
            let q = text("query");
            if q.is_empty() {
                return fail("artifacts_toolbox__search: `query` is required".into());
            }
            let k = args
                .get("k")
                .and_then(Value::as_f64)
                .filter(|k| *k > 0.0)
                .map_or(8.0, |k| k.min(50.0));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Ok(json!({ "tools": search(&q, k as usize) }))
        }
        "describe" => {
            let id = text("id");
            if id.is_empty() {
                return fail("artifacts_toolbox__describe: `id` is required".into());
            }
            describe(&id).map_or_else(
                || {
                    fail(format!(
                        "artifacts_toolbox__describe: unknown tool \"{id}\" — try artifacts_toolbox__search"
                    ))
                },
                Ok,
            )
        }
        "design" => Ok(json!({ "guide": DESIGN_GUIDE })),
        "validate" => {
            if !args.get("sources").is_some_and(Value::is_array) {
                return fail("artifacts_toolbox__validate: `sources` must be an array".into());
            }
            let mut spec = Map::new();
            for k in ["sources", "transforms", "widgets", "exports"] {
                if let Some(v) = args.get(k).filter(|v| v.is_array()) {
                    spec.insert(k.into(), v.clone());
                }
            }
            validate_pipeline(&Value::Object(spec)).map_err(ToolError::Failed)
        }
        _ => Ok(json!({ "error": format!("Tool 'artifacts_toolbox__{name}' not found") })),
    }
}

impl ToolGroup for ArtifactsToolbox {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        _: &ToolContext,
    ) -> Result<Value, ToolError> {
        run(name, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        serde_json::from_value(v).expect("object")
    }

    #[test]
    fn discovery_and_validation_run() {
        let all = run("list", &args(json!({}))).expect("list");
        let first = all["tools"][0]["id"].as_str().expect("an entry").to_owned();
        let one = run("describe", &args(json!({ "id": first }))).expect("describe");
        assert_eq!(one["id"], json!(first));
        assert!(run("describe", &args(json!({ "id": "nope" }))).is_err());
        assert!(run("search", &args(json!({ "query": " " }))).is_err());
        let bad = run("validate", &args(json!({ "sources": [] }))).expect("validate");
        assert_eq!(bad["ok"], json!(false));
        assert!(
            run("design", &args(json!({}))).expect("design")["guide"]
                .as_str()
                .is_some_and(|g| !g.is_empty())
        );
    }
}
