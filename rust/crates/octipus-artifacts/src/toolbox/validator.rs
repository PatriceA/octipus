//! `validatePipeline` (src/core/artifacts/toolbox/validator.ts): a dry run of
//! an artifact's toolbox wiring, executing no tool. `artifacts_toolbox__validate`'s
//! answer, `{ ok, errors, warnings }`.
//!
//! The spec is the agent's JSON as given, so JavaScript's reads apply: a
//! missing key is `undefined`, `String()` shapes the messages, and reading a
//! field of a `null` entry throws (returned as the error).

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::{family, js_str, registry};

#[derive(Default)]
struct Issues {
    errors: Vec<Value>,
    warnings: Vec<Value>,
}

impl Issues {
    fn error(&mut self, path: String, message: String) {
        self.errors.push(issue(path, message, "error"));
    }
    fn warning(&mut self, path: String, message: String) {
        self.warnings.push(issue(path, message, "warning"));
    }
}

/// `ValidationIssue`.
fn issue(path: String, message: String, severity: &str) -> Value {
    let mut m = Map::new();
    m.insert("path".into(), Value::String(path));
    m.insert("message".into(), Value::String(message));
    m.insert("severity".into(), severity.into());
    Value::Object(m)
}

/// `/^[a-zA-Z_][a-zA-Z0-9_]*$/`.
fn identifier(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `/^[a-zA-Z0-9_-]+$/`.
fn slug(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(octipus_models::js::truthy)
}

/// `${value}` (`undefined` when missing).
fn show(v: Option<&Value>) -> Result<String, String> {
    v.map_or_else(|| Ok("undefined".into()), js_str)
}

/// `Object.entries(v ?? {})` for the shapes JSON has.
// ponytail: a string's entries (its characters) are not modelled; a string
// where an object belongs is read as `{}`.
fn entries(v: Option<&Value>) -> Vec<(String, Value)> {
    match v {
        Some(Value::Object(o)) => o.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v.clone()))
            .collect(),
        _ => vec![],
    }
}

/// `entry.<field>`: an object's field, `undefined` on other values, a throw
/// on `null`.
fn read<'a>(entry: &'a Value, field: &str) -> Result<Option<&'a Value>, String> {
    match entry {
        Value::Null => Err(format!(
            "Cannot read properties of null (reading '{field}')"
        )),
        Value::Object(o) => Ok(o.get(field)),
        _ => Ok(None),
    }
}

/// `registry.get(id)` on a value: only a string can name a tool.
fn tool_of(id: &Value) -> Option<(&'static str, &'static Map<String, Value>)> {
    let id = id.as_str()?;
    Some((family(id)?.as_str(), registry::params(id)?))
}

/// `checkParam`.
fn check_param(issues: &mut Issues, path: String, value: Option<&Value>, spec: &Value) {
    let required = truthy(spec.get("required"));
    let Some(value) = value.filter(|v| !v.is_null()) else {
        if required {
            issues.error(path, "missing required parameter".into());
        }
        return;
    };
    let actual = match value {
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Object(_) | Value::Null => "object",
    };
    let want = spec.get("type").and_then(Value::as_str).unwrap_or_default();
    if actual != want {
        issues.error(path, format!("expected {want}, got {actual}"));
        return;
    }
    if let Some(allowed) = spec.get("enum").and_then(Value::as_array) {
        // `includes` is strict equality: an object or array never matches.
        let found = !value.is_object() && !value.is_array() && allowed.contains(value);
        if !found {
            let list = allowed
                .iter()
                .map(|v| js_str(v).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(", ");
            issues.error(path, format!("value must be one of: {list}"));
        }
    }
}

fn check_params(
    issues: &mut Issues,
    base: &str,
    params: Option<&Value>,
    specs: &Map<String, Value>,
) {
    let given = entries(params);
    for (key, spec) in specs {
        let value = given.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        check_param(issues, format!("{base}.params.{key}"), value, spec);
    }
}

/// `position ?? 0` as the sort's subtraction reads it (`NaN` compares equal).
fn position(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) if s.trim().is_empty() => 0.0,
        Some(Value::String(s)) => s.trim().parse().unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
    }
}

/// The bind and required-param checks widgets and exports share.
fn check_binds(
    issues: &mut Issues,
    base: &str,
    entry: &Value,
    specs: &Map<String, Value>,
    known: &HashSet<String>,
) -> Result<(), String> {
    let bind = entries(read(entry, "bind")?);
    for (param, expr) in &bind {
        let Value::String(expr) = expr else {
            issues.error(
                format!("{base}.bind.{param}"),
                "bind target must be a string path".into(),
            );
            continue;
        };
        let top = expr.split('.').next().unwrap_or_default();
        if !known.contains(top) {
            issues.warning(
                format!("{base}.bind.{param}"),
                format!("bind path \"{expr}\" does not resolve to a declared source/transform (top-level \"{top}\")"),
            );
        }
    }
    let params = entries(read(entry, "params")?);
    for (key, spec) in specs {
        let given = bind.iter().chain(&params).any(|(k, _)| k == key);
        if truthy(spec.get("required")) && !given {
            issues.error(
                format!("{base}.params.{key}"),
                format!("required parameter \"{key}\" is missing (provide in bind or params)"),
            );
        }
    }
    Ok(())
}

/// The family and params of `entry.toolId`, or the issue that ends the
/// entry's checks (`None`).
fn resolve_tool(
    issues: &mut Issues,
    base: &str,
    tool_id: Option<&Value>,
    want: &str,
    missing: &str,
) -> Result<Option<&'static Map<String, Value>>, String> {
    let path = format!("{base}.toolId");
    let Some(id) = tool_id.filter(|v| octipus_models::js::truthy(v)) else {
        issues.error(path, missing.into());
        return Ok(None);
    };
    let shown = js_str(id)?;
    let Some((fam, specs)) = tool_of(id) else {
        let message = if want == "collect" {
            format!(
                "unknown toolbox tool \"{shown}\" — call artifacts_toolbox__search to discover available collectors"
            )
        } else {
            format!("unknown toolbox tool \"{shown}\"")
        };
        issues.error(path, message);
        return Ok(None);
    };
    if fam != want {
        let message = if want == "collect" {
            format!(
                "tool \"{shown}\" belongs to family \"{fam}\" — sources require a \"collect\" tool"
            )
        } else {
            format!("tool \"{shown}\" is a {fam}, expected {want}")
        };
        issues.error(path, message);
        return Ok(None);
    }
    Ok(Some(specs))
}

/// `validatePipeline(spec)`: `{ ok, errors, warnings }`.
///
/// # Errors
/// Where Node's throws: a field read on a `null` entry, or `String()` of a
/// value that cannot be converted.
#[allow(clippy::too_many_lines)]
pub fn validate_pipeline(spec: &Value) -> Result<Value, String> {
    let mut issues = Issues::default();
    let list = |key: &str| {
        spec.get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let sources = list("sources");
    if sources.is_empty() {
        issues.error(
            "sources".into(),
            "pipeline must declare at least one source".into(),
        );
    }

    let mut names: HashSet<String> = HashSet::new();
    for (i, source) in sources.iter().enumerate() {
        let base = format!("sources[{i}]");
        match read(source, "name")? {
            Some(Value::String(name)) if !name.is_empty() => {
                if !identifier(name) {
                    issues.error(
                        format!("{base}.name"),
                        "source.name must be a valid identifier (letters/digits/underscore, no leading digit)".into(),
                    );
                } else if !names.insert(name.clone()) {
                    issues.error(
                        format!("{base}.name"),
                        format!("duplicate source name \"{name}\""),
                    );
                }
            }
            _ => issues.error(format!("{base}.name"), "source.name is required".into()),
        }
        let Some(specs) = resolve_tool(
            &mut issues,
            &base,
            read(source, "toolId")?,
            "collect",
            "source.toolId is required (use `artifacts_toolbox__search` to find one)",
        )?
        else {
            continue;
        };
        let params = read(source, "params")?;
        check_params(&mut issues, &base, params, specs);
        for (key, _) in entries(params) {
            if !specs.contains_key(&key) {
                let id = js_str(read(source, "toolId")?.unwrap_or(&Value::Null))?;
                issues.warning(
                    format!("{base}.params.{key}"),
                    format!("unknown parameter \"{key}\" for {id} — ignored at runtime"),
                );
            }
        }
        if read(source, "refreshSeconds")?.is_some_and(|r| !r.as_f64().is_some_and(|n| n >= 30.0)) {
            issues.error(
                format!("{base}.refreshSeconds"),
                "refreshSeconds must be a number ≥ 30".into(),
            );
        }
    }

    // Transforms run in `position` order; a name must be new and its input
    // a source or an earlier transform.
    let mut known = names;
    let transforms = list("transforms");
    let mut order: Vec<(usize, &Value)> = transforms.iter().enumerate().collect();
    if order.len() > 1 {
        if let Some((_, t)) = order.iter().find(|(_, t)| t.is_null()) {
            read(t, "position")?;
        }
        order.sort_by(|a, b| {
            let d = position(a.1.get("position")) - position(b.1.get("position"));
            d.partial_cmp(&0.0).unwrap_or(Ordering::Equal)
        });
    }
    for (i, t) in order {
        let base = format!("transforms[{i}]");
        let name = read(t, "name")?;
        let name = match name {
            Some(v) if octipus_models::js::truthy(v) && identifier(&js_str(v)?) => js_str(v)?,
            _ => {
                issues.error(
                    format!("{base}.name"),
                    "transform.name must be a valid identifier".into(),
                );
                continue;
            }
        };
        if !known.insert(name.clone()) {
            issues.error(
                format!("{base}.name"),
                format!("name \"{name}\" collides with a source or earlier transform"),
            );
        }
        let Some(specs) = resolve_tool(
            &mut issues,
            &base,
            read(t, "toolId")?,
            "transform",
            "transform.toolId is required",
        )?
        else {
            continue;
        };
        let input = read(t, "inputName")?;
        let resolves = match input {
            Some(Value::String(s)) => !s.is_empty() && known.contains(s),
            _ => false,
        };
        if !resolves {
            issues.error(
                format!("{base}.inputName"),
                format!(
                    "inputName \"{}\" does not resolve to a declared source or earlier transform",
                    show(input)?
                ),
            );
        }
        check_params(&mut issues, &base, read(t, "params")?, specs);
    }

    // Widgets: a unique slot; binds checked by their top-level name only.
    let mut slots: HashSet<String> = HashSet::new();
    for (i, w) in list("widgets").iter().enumerate() {
        let base = format!("widgets[{i}]");
        match read(w, "slot")? {
            Some(v) if octipus_models::js::truthy(v) && slug(&js_str(v)?) => {
                let slot = js_str(v)?;
                if !slots.insert(slot.clone()) {
                    issues.error(format!("{base}.slot"), format!("duplicate slot \"{slot}\""));
                }
            }
            _ => issues.error(
                format!("{base}.slot"),
                "widget.slot is required and must match [a-zA-Z0-9_-]+".into(),
            ),
        }
        if let Some(specs) = resolve_tool(
            &mut issues,
            &base,
            read(w, "toolId")?,
            "widget",
            "widget.toolId is required",
        )? {
            check_binds(&mut issues, &base, w, specs, &known)?;
        }
    }

    let mut export_ids: HashSet<String> = HashSet::new();
    for (i, e) in list("exports").iter().enumerate() {
        let base = format!("exports[{i}]");
        match read(e, "exportId")? {
            Some(v) if octipus_models::js::truthy(v) && slug(&js_str(v)?) => {
                let id = js_str(v)?;
                if !export_ids.insert(id.clone()) {
                    issues.error(
                        format!("{base}.exportId"),
                        format!("duplicate exportId \"{id}\""),
                    );
                }
            }
            _ => issues.error(
                format!("{base}.exportId"),
                "exportId is required and must match [a-zA-Z0-9_-]+".into(),
            ),
        }
        if let Some(specs) = resolve_tool(
            &mut issues,
            &base,
            read(e, "toolId")?,
            "export",
            "export.toolId is required",
        )? {
            check_binds(&mut issues, &base, e, specs, &known)?;
        }
    }

    Ok(json!({
        "ok": issues.errors.is_empty(),
        "errors": issues.errors,
        "warnings": issues.warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(v: &Value, key: &str) -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["path"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_wired_pipeline_is_ok() {
        let v = validate_pipeline(&json!({
            "sources": [{ "name": "feed", "toolId": "art_collect_rss", "params": { "url": "https://x.test/rss" }, "refreshSeconds": 60 }],
            "transforms": [{ "name": "top", "toolId": "art_transform_top_n", "inputName": "feed", "params": { "n": 3 } }],
            "widgets": [{ "slot": "main", "toolId": "art_widget_list", "bind": { "items": "top.items" } }],
            "exports": [{ "exportId": "csv", "toolId": "art_export_csv", "bind": { "rows": "top" } }],
        }))
        .unwrap();
        assert_eq!(v["errors"], json!([]), "{v}");
    }

    #[test]
    fn issues_name_their_paths() {
        let v = validate_pipeline(&json!({
            "sources": [
                { "name": "9bad", "toolId": "art_widget_list" },
                { "name": "a", "toolId": "art_collect_rss", "params": { "url": 5, "extra": 1 }, "refreshSeconds": 5 },
            ],
            "transforms": [{ "name": "a", "toolId": "nope", "inputName": "zz" }],
            "widgets": [{ "slot": "s", "toolId": "art_widget_list", "bind": { "items": "ghost.x", "x": 1 } }, { "slot": "s" }],
            "exports": [{ "exportId": "", "toolId": "art_widget_list" }],
        }))
        .unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(
            paths(&v, "errors"),
            [
                "sources[0].name",
                "sources[0].toolId",
                "sources[1].params.url",
                "sources[1].refreshSeconds",
                "transforms[0].name",
                "transforms[0].toolId",
                "widgets[0].bind.x",
                "widgets[1].slot",
                "widgets[1].toolId",
                "exports[0].exportId",
                "exports[0].toolId",
            ]
        );
        assert_eq!(
            paths(&v, "warnings"),
            ["sources[1].params.extra", "widgets[0].bind.items"]
        );
        assert_eq!(
            validate_pipeline(&json!({ "sources": [null] })).unwrap_err(),
            "Cannot read properties of null (reading 'name')"
        );
    }
}
