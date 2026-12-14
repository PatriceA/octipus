//! The exporters (src/core/artifacts/toolbox/exports/*.ts): CSV, JSON and
//! Markdown downloads of bound data.

use std::sync::LazyLock;

use octipus_models::js;
use serde_json::Value;

use super::{Params, columns_param, js_get, js_keys, js_str, num, object_keys};

/// The download an exporter returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOut {
    pub filename: String,
    pub content_type: &'static str,
    pub body: String,
}

pub(super) fn run(id: &str, p: &Params) -> Result<Option<ExportOut>, String> {
    match id {
        "art_export_csv" => csv(p).map(Some),
        "art_export_json" => json(p),
        "art_export_markdown" => markdown(p).map(Some),
        _ => Err(format!("toolbox: \"{id}\" is not an exporter")),
    }
}

/// `(params.filename ?? 'export').replace(/\.<ext>$/i, '')` + the extension.
fn filename(p: &Params, ext: &str) -> Result<String, String> {
    let name = match p.get("filename") {
        None | Some(Value::Null) => "export",
        Some(Value::String(s)) => s,
        Some(_) => return Err("(params.filename ?? \"export\").replace is not a function".into()),
    };
    let dot = format!(".{ext}");
    let stem = match name.len().checked_sub(dot.len()) {
        Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(&dot) => &name[..i],
        _ => name,
    };
    Ok(format!("{stem}{dot}"))
}

/// The rows and columns of the tabular exporters.
fn table<'a>(p: &'a Params, tool: &str) -> Result<(&'a Vec<Value>, Vec<String>), String> {
    let Some(Value::Array(rows)) = p.get("rows") else {
        return Err(format!("art_export_{tool}: `rows` must be an array"));
    };
    let cols = match columns_param(p)? {
        Some(c) => c,
        // `Object.keys(rows[0] ?? {})`.
        None => match rows.first().filter(|r| !r.is_null()) {
            Some(r) => object_keys(Some(r))?,
            None => vec![],
        },
    };
    Ok((rows, cols))
}

/// `stringify`: `null`/`undefined` empty, strings as they are, numbers and
/// booleans by `String()`, anything else as JSON.
fn cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => num(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Bool(b)) => b.to_string(),
        Some(v) => js::stringify(v),
    }
}

/// The object (or array) rows, as `!row || typeof row !== 'object'` keeps.
fn object_rows(rows: &[Value]) -> impl Iterator<Item = &Value> {
    rows.iter()
        .filter(|r| matches!(r, Value::Object(_) | Value::Array(_)))
}

static CSV_SPECIAL: LazyLock<regress::Regex> =
    LazyLock::new(|| crate::js_regex(r#"[",\r\n]"#, false));

fn quote(raw: &str) -> String {
    if CSV_SPECIAL.find(raw).is_some() {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_owned()
    }
}

fn csv(p: &Params) -> Result<ExportOut, String> {
    let (rows, cols) = table(p, "csv")?;
    let mut lines = vec![cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(",")];
    for r in object_rows(rows) {
        lines.push(
            cols.iter()
                .map(|c| quote(&cell(js_get(r, c))))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    Ok(ExportOut {
        filename: filename(p, "csv")?,
        content_type: "text/csv; charset=utf-8",
        body: lines.join("\r\n") + "\r\n",
    })
}

fn markdown(p: &Params) -> Result<ExportOut, String> {
    let (rows, cols) = table(p, "markdown")?;
    let esc = |raw: &str| {
        raw.replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace('\n', " ")
    };
    let mut lines = vec![];
    if let Some(t) = p.get("title").filter(|t| js::truthy(t)) {
        lines.push(format!("# {}", js_str(t)?));
        lines.push(String::new());
    }
    if cols.is_empty() {
        lines.push("_(no columns)_".into());
    } else {
        let row = |cells: Vec<String>| format!("| {} |", cells.join(" | "));
        lines.push(row(cols.iter().map(|c| esc(c)).collect()));
        lines.push(row(cols.iter().map(|_| "---".to_owned()).collect()));
        for r in object_rows(rows) {
            lines.push(row(cols.iter().map(|c| esc(&cell(js_get(r, c)))).collect()));
        }
    }
    Ok(ExportOut {
        filename: filename(p, "md")?,
        content_type: "text/markdown; charset=utf-8",
        body: lines.join("\n") + "\n",
    })
}

fn json(p: &Params) -> Result<Option<ExportOut>, String> {
    // `typeof indent === 'number' ? clamp(0, 8) : 2`; `JSON.stringify`'s
    // space is then truncated, and zero spaces print compact.
    let indent = p
        .get("indent")
        .and_then(Value::as_f64)
        .map_or(2.0, |i| i.clamp(0.0, 8.0));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0..=8
    let spaces = indent.trunc() as usize;
    let filename = filename(p, "json")?;
    // `JSON.stringify(undefined)` is `undefined`: no body.
    let Some(data) = p.get("data") else {
        return Ok(None);
    };
    let body = if spaces == 0 {
        js::stringify(data)
    } else {
        pretty(data, &" ".repeat(spaces), "")
    };
    Ok(Some(ExportOut {
        filename,
        content_type: "application/json; charset=utf-8",
        body,
    }))
}

/// `JSON.stringify(v, null, gap)`.
fn pretty(v: &Value, gap: &str, at: &str) -> String {
    let inner = format!("{at}{gap}");
    match v {
        Value::Array(a) if !a.is_empty() => {
            let items: Vec<String> = a
                .iter()
                .map(|x| format!("{inner}{}", pretty(x, gap, &inner)))
                .collect();
            format!("[\n{}\n{at}]", items.join(",\n"))
        }
        Value::Object(o) if !o.is_empty() => {
            let items: Vec<String> = js_keys(o)
                .into_iter()
                .map(|k| {
                    format!(
                        "{inner}{}: {}",
                        js::stringify(&Value::from(k.as_str())),
                        pretty(&o[k], gap, &inner)
                    )
                })
                .collect();
            format!("{{\n{}\n{at}}}", items.join(",\n"))
        }
        other => js::stringify(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value)]
    fn e(id: &str, p: Value) -> Result<Option<ExportOut>, String> {
        run(id, p.as_object().unwrap())
    }

    #[test]
    fn csv_quotes_and_names() {
        let o = e("art_export_csv", json!({"rows": [{"a": "x,y", "b": {"c": 1}}, 3, {"a": null, "b": 2.5}], "filename": "Report.CSV"}))
            .unwrap()
            .unwrap();
        assert_eq!(o.filename, "Report.csv");
        assert_eq!(o.body, "a,b\r\n\"x,y\",\"{\"\"c\"\":1}\"\r\n,2.5\r\n");
        assert_eq!(
            e("art_export_csv", json!({"rows": "x"})).unwrap_err(),
            "art_export_csv: `rows` must be an array"
        );
        assert_eq!(
            e("art_export_csv", json!({"rows": []}))
                .unwrap()
                .unwrap()
                .body,
            "\r\n"
        );
    }

    #[test]
    fn markdown_table() {
        let o = e(
            "art_export_markdown",
            json!({"rows": [{"a": "p|q", "b": "l1\nl2"}], "title": "T"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            o.body,
            "# T\n\n| a | b |\n| --- | --- |\n| p\\|q | l1 l2 |\n"
        );
        assert_eq!(o.filename, "export.md");
        assert_eq!(
            e("art_export_markdown", json!({"rows": []}))
                .unwrap()
                .unwrap()
                .body,
            "_(no columns)_\n"
        );
    }

    #[test]
    fn json_pretty_like_javascript() {
        let o = e(
            "art_export_json",
            json!({"data": {"b": [1, 2.0, {}], "1": [], "a": "x"}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            o.body,
            "{\n  \"1\": [],\n  \"b\": [\n    1,\n    2,\n    {}\n  ],\n  \"a\": \"x\"\n}"
        );
        let c = e(
            "art_export_json",
            json!({"data": [1], "indent": 0.5, "filename": "d.json"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!((c.body.as_str(), c.filename.as_str()), ("[1]", "d.json"));
        assert_eq!(e("art_export_json", json!({})).unwrap(), None);
    }
}
