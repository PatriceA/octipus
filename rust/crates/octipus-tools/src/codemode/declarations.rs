//! `@earendil-works/pi-codemode`'s `declarations.ts`: the TypeScript a
//! script reads from `describeTool(name)`. Model-facing, so it renders
//! exactly as the library does.

use std::collections::HashSet;

use octipus_models::js::{number_to_string, stringify, trim, utf16_len};
use serde_json::{Map, Value};

use super::source::to_identifier;

const INDENT: &str = "  ";
/// `DEFAULT_INPUT_SCHEMA_MAX_CHARS`.
const INPUT_MAX_CHARS: usize = 16_000;
/// Local `$ref` expansions per rendered schema.
const MAX_REF_EXPANSIONS: usize = 32;
const TAG_KEYWORDS: [&str; 11] = [
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
];
const LOWER_BOUNDS: [&str; 4] = ["minimum", "exclusiveMinimum", "minLength", "minItems"];
const UPPER_BOUNDS: [&str; 4] = ["maximum", "exclusiveMaximum", "maxLength", "maxItems"];
const MAX_TAG_CHARS: usize = 80;

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}')
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// `renderDeclarations({ tools: [tool] })` for one tool.
#[must_use]
pub fn render_tool(name: &str, description: &str, input_schema: &Value) -> String {
    format!(
        "declare const tools: {{\n{}{INDENT}{}\n}};",
        doc_comment(description, INDENT),
        tool_signature(name, input_schema)
    )
}

/// `renderToolSignature`.
fn tool_signature(name: &str, input_schema: &Value) -> String {
    format!(
        "{}(args: {}): Promise<unknown>;",
        to_identifier(name),
        schema_to_type(input_schema, Some(INPUT_MAX_CHARS))
    )
}

fn doc_comment(description: &str, indent: &str) -> String {
    let text = trim(description);
    if text.is_empty() {
        return String::new();
    }
    let text = text.replace("*/", "*\\/");
    // `split(/\r?\n/)`
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if let [line] = lines.as_slice() {
        return format!("{indent}/** {line} */\n");
    }
    let body: Vec<String> = lines
        .iter()
        .map(|l| {
            if l.is_empty() {
                format!("{indent} *")
            } else {
                format!("{indent} * {l}")
            }
        })
        .collect();
    format!("{indent}/**\n{}\n{indent} */\n", body.join("\n"))
}

fn property_key(name: &str) -> String {
    if is_identifier(name) {
        name.to_owned()
    } else {
        stringify(&Value::String(name.to_owned()))
    }
}

fn union(types: Vec<String>) -> String {
    let mut unique: Vec<String> = Vec::new();
    for t in types {
        if !unique.contains(&t) {
            unique.push(t);
        }
    }
    if unique.iter().any(|t| t == "unknown") {
        return "unknown".into();
    }
    if unique.is_empty() {
        "never".into()
    } else {
        unique.join(" | ")
    }
}

struct Context<'a> {
    root: &'a Value,
    resolving: HashSet<String>,
    expansions: usize,
    tags: bool,
}

/// `schemaToType`: a JSON Schema as a TypeScript type expression.
#[must_use]
pub fn schema_to_type(schema: &Value, max_chars: Option<usize>) -> String {
    let render = |tags| {
        to_type(
            schema,
            &mut Context {
                root: schema,
                resolving: HashSet::new(),
                expansions: 0,
                tags,
            },
        )
    };
    let typed = render(true);
    let Some(max) = max_chars else { return typed };
    if utf16_len(&typed) <= max {
        return typed;
    }
    let untagged = render(false);
    if utf16_len(&untagged) <= max {
        untagged
    } else {
        "unknown".into()
    }
}

/// JavaScript's `decodeURIComponent`, `None` where it throws.
fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `resolveSchemaRef`: the subschema a local `$ref` names in `root`.
fn resolve_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    if reference != "#" && !reference.starts_with("#/") {
        return None;
    }
    let mut current = root;
    for segment in reference
        .get(2..)
        .unwrap_or("")
        .split('/')
        .filter(|s| !s.is_empty())
    {
        let key = decode_uri_component(segment)?
            .replace("~1", "/")
            .replace("~0", "~");
        current = current.as_object()?.get(&key)?;
    }
    matches!(current, Value::Bool(_) | Value::Object(_)).then_some(current)
}

fn to_type(schema: &Value, ctx: &mut Context<'_>) -> String {
    let obj = match schema {
        Value::Bool(false) => return "never".into(),
        Value::Object(o) => o,
        _ => return "unknown".into(),
    };
    if let Some(Value::String(reference)) = obj.get("$ref") {
        if ctx.resolving.contains(reference) || ctx.expansions >= MAX_REF_EXPANSIONS {
            return "unknown".into();
        }
        let Some(target) = resolve_ref(reference, ctx.root) else {
            return "unknown".into();
        };
        ctx.expansions += 1;
        ctx.resolving.insert(reference.clone());
        let out = to_type(target, ctx);
        ctx.resolving.remove(reference);
        return out;
    }
    if let Some(c) = obj.get("const") {
        return stringify(c);
    }
    if let Some(Value::Array(values)) = obj.get("enum") {
        return union(values.iter().map(stringify).collect());
    }
    let variants = match (obj.get("anyOf"), obj.get("oneOf")) {
        (Some(Value::Array(v)), _) | (_, Some(Value::Array(v))) => Some(v),
        _ => None,
    };
    if let Some(variants) = variants {
        return union(variants.iter().map(|v| to_type(v, ctx)).collect());
    }
    if let Some(Value::Array(all)) = obj.get("allOf") {
        let parts: Vec<String> = all
            .iter()
            .map(|p| to_type(p, ctx))
            .filter(|p| p != "unknown")
            .collect();
        if parts.is_empty() {
            return "unknown".into();
        }
        return parts
            .into_iter()
            .map(|p| {
                if p.contains(" | ") {
                    format!("({p})")
                } else {
                    p
                }
            })
            .collect::<Vec<_>>()
            .join(" & ");
    }
    match obj.get("type") {
        Some(Value::Array(types)) => union(
            types
                .iter()
                .map(|entry| {
                    let mut one = obj.clone();
                    one.insert("type".into(), entry.clone());
                    to_type(&Value::Object(one), ctx)
                })
                .collect(),
        ),
        Some(Value::String(t)) => match t.as_str() {
            "string" => "string".into(),
            "number" | "integer" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => array_type(obj, ctx),
            "object" => object_type(obj, ctx),
            _ => "unknown".into(),
        },
        Some(_) => "unknown".into(),
        None => {
            if ["properties", "additionalProperties", "required"]
                .iter()
                .any(|k| obj.contains_key(*k))
            {
                object_type(obj, ctx)
            } else if obj.contains_key("items") || obj.contains_key("prefixItems") {
                array_type(obj, ctx)
            } else {
                "unknown".into()
            }
        }
    }
}

fn array_type(schema: &Map<String, Value>, ctx: &mut Context<'_>) -> String {
    match schema.get("items") {
        Some(items) if !items.is_array() => return format!("Array<{}>", to_type(items, ctx)),
        _ => {}
    }
    let tuple = match (schema.get("prefixItems"), schema.get("items")) {
        (Some(Value::Array(t)), _) | (_, Some(Value::Array(t))) => t.as_slice(),
        _ => &[],
    };
    if tuple.is_empty() {
        return "unknown[]".into();
    }
    let items: Vec<String> = tuple.iter().map(|t| to_type(t, ctx)).collect();
    format!("[{}]", items.join(", "))
}

fn description_of(property: &Value) -> &str {
    property
        .get("description")
        .and_then(Value::as_str)
        .map_or("", trim)
}

/// `constraintTags`: what a property's TypeScript type cannot express.
#[allow(clippy::too_many_lines)] // one pass, as the library's
fn constraint_tags(schema: &Value) -> String {
    let Value::Object(property) = schema else {
        return String::new();
    };
    let variants = match property.get("anyOf") {
        Some(Value::Array(v)) => Some(v),
        _ => property.get("oneOf").and_then(Value::as_array),
    };
    let non_null: Vec<&Value> = variants.map_or_else(Vec::new, |v| {
        v.iter()
            .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"))
            .collect()
    });
    let mut branches = vec![property.clone()];
    if let [Value::Object(branch)] = non_null.as_slice() {
        branches.push(branch.clone());
    }
    // Draft-04 boolean exclusive bounds.
    for s in &mut branches {
        for (exclusive, bound) in [
            ("exclusiveMinimum", "minimum"),
            ("exclusiveMaximum", "maximum"),
        ] {
            if s.get(exclusive) == Some(&Value::Bool(true)) {
                let value = s.shift_remove(bound);
                match value {
                    Some(v) => s.insert(exclusive.into(), v),
                    None => s.shift_remove(exclusive),
                };
            }
        }
    }
    let mut tags: Vec<String> = Vec::new();
    let is_integer = |t: Option<&Value>| match t {
        Some(Value::String(s)) => s == "integer",
        Some(Value::Array(a)) => a.iter().any(|v| v == "integer"),
        _ => false,
    };
    if branches.iter().any(|s| is_integer(s.get("type"))) {
        tags.push("@integer".into());
    }
    for keyword in TAG_KEYWORDS {
        let values: Vec<Option<&Value>> = branches.iter().map(|s| s.get(keyword)).collect();
        let lower = LOWER_BOUNDS.contains(&keyword);
        if lower || UPPER_BOUNDS.contains(&keyword) {
            let numbers: Vec<f64> = values
                .iter()
                .filter_map(|v| v.and_then(Value::as_f64))
                .collect();
            if numbers.is_empty() {
                continue;
            }
            let pick = if lower {
                numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            } else {
                numbers.iter().copied().fold(f64::INFINITY, f64::min)
            };
            tags.push(format!("@{keyword} {}", number_to_string(pick)));
            continue;
        }
        let mut seen: Vec<&Value> = Vec::new();
        for v in values.into_iter().flatten() {
            if seen.contains(&v) {
                continue;
            }
            seen.push(v);
            match v {
                Value::Number(n) => {
                    tags.push(format!(
                        "@{keyword} {}",
                        number_to_string(n.as_f64().unwrap_or(0.0))
                    ));
                }
                Value::String(s) => tags.push(format!("@{keyword} {s}")),
                _ => {}
            }
        }
    }
    if branches
        .iter()
        .any(|s| s.get("uniqueItems") == Some(&Value::Bool(true)))
    {
        tags.push("@uniqueItems".into());
    }
    match property.get("default") {
        None | Some(Value::Null) => {}
        Some(d) => tags.push(format!("@default {}", stringify(d))),
    }
    if property.get("deprecated") == Some(&Value::Bool(true)) {
        tags.push("@deprecated".into());
    }
    tags.into_iter()
        .filter(|t| utf16_len(t) <= MAX_TAG_CHARS)
        .map(|t| {
            t.chars()
                .map(|c| {
                    if is_line_terminator(c) {
                        format!("\\u{:04x}", u32::from(c))
                    } else {
                        c.to_string()
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn object_type(schema: &Map<String, Value>, ctx: &mut Context<'_>) -> String {
    let empty = Map::new();
    let properties = match schema.get("properties") {
        Some(Value::Object(p)) => p,
        _ => &empty,
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    // `Object.keys(...).sort()`: UTF-16 code unit order.
    let mut names: Vec<&String> = properties.keys().collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut members: Vec<String> = names
        .iter()
        .map(|name| {
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            format!(
                "{}{optional}: {};",
                property_key(name),
                to_type(&properties[name.as_str()], ctx)
            )
        })
        .collect();
    match schema.get("additionalProperties") {
        None if names.is_empty() => members.push("[key: string]: unknown;".into()),
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => members.push("[key: string]: unknown;".into()),
        Some(additional) => members.push(format!("[key: string]: {};", to_type(additional, ctx))),
    }
    if members.is_empty() {
        return "{}".into();
    }
    let comments: Vec<Vec<String>> = names
        .iter()
        .map(|name| {
            let property = &properties[name.as_str()];
            let mut lines: Vec<String> = description_of(property)
                .split(is_line_terminator)
                .map(|l| trim(l).to_owned())
                .filter(|l| !l.is_empty())
                .collect();
            if ctx.tags {
                let tags = constraint_tags(property);
                if !tags.is_empty() {
                    lines.push(tags);
                }
            }
            lines
        })
        .collect();
    if comments.iter().all(Vec::is_empty) {
        return format!("{{ {} }}", members.join(" "));
    }
    let mut lines = vec!["{".to_owned()];
    for (comment, member) in comments.iter().zip(&members) {
        for line in comment {
            lines.push(format!("{INDENT}// {line}"));
        }
        lines.push(format!(
            "{INDENT}{}",
            member.replace('\n', &format!("\n{INDENT}"))
        ));
    }
    for member in &members[names.len()..] {
        lines.push(format!("{INDENT}{member}"));
    }
    lines.push("}".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_like_the_library() {
        let schema =
            json!({ "type": "object", "properties": { "value": {} }, "required": ["value"] });
        assert_eq!(
            render_tool("probe__echo", "Echo generated test data.", &schema),
            "declare const tools: {\n  /** Echo generated test data. */\n  probe__echo(args: { value: unknown; }): Promise<unknown>;\n};"
        );
        let schema = json!({ "type": "object", "properties": {
            "path": { "type": "string", "description": "File path" },
            "limit": { "type": "integer", "minimum": 1, "default": 20 },
            "mode": { "enum": ["a", "b"] },
            "my-key": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
        }, "required": ["path"], "additionalProperties": false });
        assert_eq!(
            schema_to_type(&schema, None),
            "{\n  // @integer @minimum 1 @default 20\n  limit?: number;\n  mode?: \"a\" | \"b\";\n  \"my-key\"?: string | null;\n  // File path\n  path: string;\n}"
        );
        assert_eq!(
            schema_to_type(&json!({ "type": "object" }), None),
            "{ [key: string]: unknown; }"
        );
        assert_eq!(
            schema_to_type(&json!({ "items": { "type": "number" } }), None),
            "Array<number>"
        );
        assert_eq!(
            schema_to_type(
                &json!({ "$defs": { "N": { "$ref": "#/$defs/N" } }, "$ref": "#/$defs/N" }),
                None
            ),
            "unknown"
        );
        assert_eq!(
            schema_to_type(
                &json!({ "allOf": [{ "type": ["string", "null"] }, {}] }),
                None
            ),
            "(string | null)"
        );
        assert_eq!(
            doc_comment("a\r\n\nb */", ""),
            "/**\n * a\n *\n * b *\\/\n */\n"
        );
        // Recorded from pi-codemode's schemaToType.
        let edge = json!({ "type": "object", "properties": {
            "n": { "type": ["integer", "null"], "exclusiveMinimum": true, "minimum": 0, "maximum": 1.5, "pattern": "a\nb", "format": "uri" },
            "t": { "prefixItems": [{ "type": "string" }, { "const": 3 }] },
        } });
        assert_eq!(
            schema_to_type(&edge, None),
            "{\n  // @integer @exclusiveMinimum 0 @maximum 1.5 @pattern a\\u000ab @format uri\n  n?: number | null;\n  t?: [string, 3];\n}"
        );
    }
}
