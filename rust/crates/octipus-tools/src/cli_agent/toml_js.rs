//! TOML as the CLI adapters read and wrote it with `smol-toml` 1.9: [`parse`]
//! into a JSON tree (keys in file order) and [`stringify`] with smol-toml's
//! exact layout, so the config files Grok Build and Mistral Vibe read are
//! byte-identical to Node's.

use std::fmt::Write as _;

use octipus_models::js::{number_to_string, stringify as json_stringify};
use serde_json::{Map, Value};

/// `parse(text)` from smol-toml: tables become objects in file order.
///
/// ponytail: datetimes become strings and integers outside ±2^53 lose
/// precision (smol-toml keeps a `TomlDate` and refuses such integers); vendor
/// configs hold neither. Keep a TOML value type if one ever does.
///
/// # Errors
/// The text is not TOML.
pub fn parse(text: &str) -> Result<Map<String, Value>, String> {
    let table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    Ok(table.into_iter().map(|(k, v)| (k, to_json(v))).collect())
}

fn to_json(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(to_json).collect()),
        toml::Value::Table(t) => {
            Value::Object(t.into_iter().map(|(k, v)| (k, to_json(v))).collect())
        }
    }
}

fn is_bare_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn format_string(s: &str) -> String {
    json_stringify(&Value::String(s.to_owned())).replace('\u{7f}', "\\u007f")
}

fn format_key(k: &str) -> String {
    if is_bare_key(k) {
        k.to_owned()
    } else {
        format_string(k)
    }
}

fn format_number(n: &serde_json::Number) -> String {
    let f = n.as_f64().unwrap_or_default();
    // smol-toml: an integer beyond the safe range is written as a float.
    if f.fract() == 0.0 && f.abs() > 9_007_199_254_740_991.0 && f.abs() < 1e21 {
        format!("{f:.1}")
    } else {
        number_to_string(f)
    }
}

fn value(v: &Value) -> Result<String, String> {
    match v {
        Value::Null => Err("Cannot read properties of null".into()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(format_number(n)),
        Value::String(s) => Ok(format_string(s)),
        Value::Object(o) => {
            if o.is_empty() {
                return Ok("{}".into());
            }
            let parts = o
                .iter()
                .map(|(k, v)| Ok(format!("{} = {}", format_key(k), value(v)?)))
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("{{ {} }}", parts.join(", ")))
        }
        Value::Array(a) => {
            if a.is_empty() {
                return Ok("[]".into());
            }
            let parts = a
                .iter()
                .map(|v| {
                    if v.is_null() {
                        Err("arrays cannot contain null or undefined values".into())
                    } else {
                        value(v)
                    }
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("[ {} ]", parts.join(", ")))
        }
    }
}

fn table(
    table_key: Option<&str>,
    obj: &Map<String, Value>,
    prefix: &str,
) -> Result<String, String> {
    let mut preamble = String::new();
    let mut tables = String::new();
    let mut push_table = |t: String| {
        if !tables.is_empty() {
            tables.push('\n');
        }
        tables.push_str(&t);
    };
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let key = format_key(k);
        let full = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match v {
            Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_object) => {
                let mut res = String::new();
                for item in a {
                    if !res.is_empty() {
                        res.push('\n');
                    }
                    let _ = writeln!(res, "[[{full}]]");
                    res.push_str(&table(
                        None,
                        item.as_object().unwrap_or(&Map::new()),
                        &full,
                    )?);
                }
                push_table(res);
            }
            Value::Object(o) => push_table(table(Some(&full), o, &full)?),
            _ => {
                let _ = writeln!(preamble, "{key} = {}", value(v)?);
            }
        }
    }
    if let Some(tk) = table_key
        && (!preamble.is_empty() || tables.is_empty())
    {
        preamble = if preamble.is_empty() {
            format!("[{tk}]")
        } else {
            format!("[{tk}]\n{preamble}")
        };
    }
    Ok(match (preamble.is_empty(), tables.is_empty()) {
        (false, false) => format!("{preamble}\n{tables}"),
        (false, true) => preamble,
        _ => tables,
    })
}

/// smol-toml's `stringify(obj)`.
///
/// # Errors
/// A `null` inside an array or inline table, which smol-toml refuses.
pub fn stringify(obj: &Map<String, Value>) -> Result<String, String> {
    let mut s = table(None, obj, "")?;
    if !s.ends_with('\n') {
        s.push('\n');
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn layout_matches_smol_toml() {
        let v = json!({ "a": 1, "cli": { "x": false }, "empty": {}, "list": [{ "name": "n", "env": { "K": "v" } }],
            "nested": { "inner": { "b": [1, "two"] } }, "weird key": "\u{7f}" });
        let text = stringify(v.as_object().unwrap()).unwrap();
        assert_eq!(
            text,
            "a = 1\n\"weird key\" = \"\\u007f\"\n\n[cli]\nx = false\n\n[empty]\n[[list]]\nname = \"n\"\n\n[list.env]\nK = \"v\"\n\n[nested.inner]\nb = [ 1, \"two\" ]\n"
        );
        assert_eq!(parse(&text).unwrap()["list"][0]["env"]["K"], "v");
    }
}
