//! The widgets (src/core/artifacts/toolbox/widgets/*.ts): server-rendered
//! HTML blocks over their (bound) parameters. Output strings, whitespace
//! included, are Node's byte for byte.
#![allow(clippy::format_push_string, clippy::format_collect)] // HTML is built like Node's template literals; `write!` would add an unreachable fmt::Error path.

use std::f64::consts::PI;
use std::sync::LazyLock;

use octipus_models::js;
use serde_json::Value;

use super::css::{
    BAR_CSS, HM_CSS, JSON_CSS, KPI_CSS, LIST_CSS, MD_CSS, MERMAID_CSS, PIE_CSS, TABLE_CSS,
};
use super::{
    Params, WidgetOut, as_array, as_number, as_string, columns_param, esc, esc_value, js_keys,
    js_str, locale_compare, num, object_keys, path, str_param, to_fixed,
};

pub(super) fn run(id: &str, p: &Params) -> Result<WidgetOut, String> {
    match id {
        "art_widget_bar_chart" => bar_chart(p),
        "art_widget_heatmap" => heatmap(p),
        "art_widget_json_tree" => Ok(json_tree(p)),
        "art_widget_kpi_card" => kpi_card(p),
        "art_widget_list" => list(p),
        "art_widget_markdown" => markdown(p),
        "art_widget_mermaid" => mermaid(p),
        "art_widget_pie_chart" => pie_chart(p),
        "art_widget_table" => table(p),
        _ => Err(format!("toolbox: \"{id}\" is not a widget")),
    }
}

#[allow(clippy::unnecessary_wraps)] // the shape every widget returns
fn out(html: String, css: &'static str) -> Result<WidgetOut, String> {
    Ok(WidgetOut {
        html,
        css: Some(css),
    })
}

/// `<p class="aw-empty">…</p>` with `params.emptyText ?? default`.
fn empty(p: &Params, default: &str) -> Result<WidgetOut, String> {
    let text = match p.get("emptyText") {
        None | Some(Value::Null) => esc(default),
        v => esc_value(v)?,
    };
    Ok(WidgetOut {
        html: format!("<p class=\"aw-empty\">{text}</p>"),
        css: None,
    })
}

// ── table ────────────────────────────────────────────────────────────

fn table(p: &Params) -> Result<WidgetOut, String> {
    let rows = as_array(p.get("rows"));
    if rows.is_empty() {
        return empty(p, "No rows.");
    }
    let cols = match columns_param(p)? {
        Some(c) => c,
        None => object_keys(rows.first())?,
    };
    let labels = p.get("columnLabels");
    let mut head = String::new();
    for c in &cols {
        let label = match labels.and_then(|l| super::js_get(l, c)) {
            None | Some(Value::Null) => esc(&label_for(c)),
            v => esc_value(v)?,
        };
        head.push_str(&format!("<th>{label}</th>"));
    }
    let mut body = String::new();
    for row in rows {
        body.push_str("<tr>");
        for c in &cols {
            body.push_str(&format!(
                "<td>{}</td>",
                esc(&as_string(path(Some(row), c))?)
            ));
        }
        body.push_str("</tr>");
    }
    out(
        format!(
            "<div class=\"aw-table-wrap\"><table class=\"aw-table\"><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table></div>"
        ),
        TABLE_CSS,
    )
}

/// `labelFor`: the last non-numeric segment, `_` as spaces, each word's
/// first character upper-cased (`\b\w`).
fn label_for(path: &str) -> String {
    let last = path
        .split('.')
        .rfind(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(path);
    let mut out = String::with_capacity(last.len());
    let mut prev_word = false;
    for c in last.replace('_', " ").chars() {
        let word = c.is_ascii_alphanumeric() || c == '_';
        out.push(if word && !prev_word {
            c.to_ascii_uppercase()
        } else {
            c
        });
        prev_word = word;
    }
    out
}

// ── list ─────────────────────────────────────────────────────────────

fn list(p: &Params) -> Result<WidgetOut, String> {
    let items = as_array(p.get("items"));
    if items.is_empty() {
        return empty(p, "Nothing here yet.");
    }
    let title_path = str_param(p, "titlePath", "title")?;
    let link_path = str_param(p, "linkPath", "link")?;
    let summary_path = str_param(p, "summaryPath", "summary")?;
    let meta_path = str_param(p, "metaPath", "pubDate")?;
    let mut li = String::new();
    for item in items {
        let item = Some(item);
        let title = esc(&as_string(path(item, &title_path))?);
        let link = as_string(path(item, &link_path))?;
        let summary = esc(&as_string(path(item, &summary_path))?);
        let meta = esc(&as_string(path(item, &meta_path))?);
        let title_el = if link.is_empty() {
            format!("<span class=\"aw-list-title\">{title}</span>")
        } else {
            format!(
                "<a href=\"{}\" class=\"aw-list-title\">{title}</a>",
                esc(&link)
            )
        };
        let meta_el = if meta.is_empty() {
            String::new()
        } else {
            format!("<div class=\"aw-list-meta\">{meta}</div>")
        };
        let sum_el = if summary.is_empty() {
            String::new()
        } else {
            format!("<p class=\"aw-list-summary\">{summary}</p>")
        };
        li.push_str(&format!("<li>{title_el}{meta_el}{sum_el}</li>"));
    }
    out(format!("<ul class=\"aw-list\">{li}</ul>"), LIST_CSS)
}

// ── kpi_card ─────────────────────────────────────────────────────────

fn kpi_card(p: &Params) -> Result<WidgetOut, String> {
    let formatted = match as_number(p.get("value")) {
        Some(n) => to_fixed(n, p.get("precision").and_then(Value::as_f64).unwrap_or(0.0))?,
        None => as_string(p.get("value"))?,
    };
    let truthy = |k: &str| p.get(k).filter(|v| js::truthy(v));
    let unit = match truthy("unit") {
        Some(u) => format!("<span class=\"aw-kpi-unit\">{}</span>", esc(&js_str(u)?)),
        None => String::new(),
    };
    let delta_text = as_string(p.get("delta"))?;
    let delta = if delta_text.is_empty() {
        String::new()
    } else {
        let sign = if delta_text.starts_with('-') {
            "neg"
        } else {
            "pos"
        };
        format!(
            "<div class=\"aw-kpi-delta {sign}\">{}</div>",
            esc(&delta_text)
        )
    };
    let label = match truthy("label") {
        Some(l) => format!("<div class=\"aw-kpi-label\">{}</div>", esc(&js_str(l)?)),
        None => String::new(),
    };
    out(
        format!(
            "<div class=\"aw-kpi\"><div class=\"aw-kpi-value\">{}{unit}</div>{delta}{label}</div>",
            esc(&formatted)
        ),
        KPI_CSS,
    )
}

// ── json_tree ────────────────────────────────────────────────────────

fn json_tree(p: &Params) -> WidgetOut {
    let open_to = p.get("expandDepth").and_then(Value::as_f64).unwrap_or(1.0);
    WidgetOut {
        html: format!(
            "<div class=\"aw-json\">{}</div>",
            json_node(p.get("data"), 0.0, open_to)
        ),
        css: Some(JSON_CSS),
    }
}

fn json_node(value: Option<&Value>, depth: f64, open_to: f64) -> String {
    let open = if depth < open_to { " open" } else { "" };
    match value {
        None => "<span class=\"aw-json-unknown\">undefined</span>".into(),
        Some(Value::Null) => "<span class=\"aw-json-null\">null</span>".into(),
        Some(Value::String(s)) => format!("<span class=\"aw-json-str\">\"{}\"</span>", esc(s)),
        Some(Value::Number(n)) => {
            format!(
                "<span class=\"aw-json-num\">{}</span>",
                esc(&num(n.as_f64().unwrap_or(f64::NAN)))
            )
        }
        Some(Value::Bool(b)) => format!("<span class=\"aw-json-bool\">{b}</span>"),
        Some(Value::Array(a)) if a.is_empty() => "<span class=\"aw-json-empty\">[]</span>".into(),
        Some(Value::Array(a)) => {
            let rows: String = a
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    format!(
                        "<div class=\"aw-json-row\"><span class=\"aw-json-key\">{i}:</span> {}</div>",
                        json_node(Some(v), depth + 1.0, open_to)
                    )
                })
                .collect();
            format!(
                "<details class=\"aw-json-node\"{open}><summary>Array({})</summary>{rows}</details>",
                a.len()
            )
        }
        Some(Value::Object(o)) if o.is_empty() => "<span class=\"aw-json-empty\">{}</span>".into(),
        Some(Value::Object(o)) => {
            let rows: String = js_keys(o)
                .into_iter()
                .map(|k| {
                    format!(
                        "<div class=\"aw-json-row\"><span class=\"aw-json-key\">{}:</span> {}</div>",
                        esc(k),
                        json_node(o.get(k), depth + 1.0, open_to)
                    )
                })
                .collect();
            format!(
                "<details class=\"aw-json-node\"{open}><summary>{{{}}}</summary>{rows}</details>",
                o.len()
            )
        }
    }
}

// ── mermaid ──────────────────────────────────────────────────────────

fn mermaid(p: &Params) -> Result<WidgetOut, String> {
    let source = as_string(p.get("source"))?;
    if js::trim(&source).is_empty() {
        return Err("art_widget_mermaid: `source` is required".into());
    }
    let caption = match p.get("caption").filter(|v| js::truthy(v)) {
        Some(c) => format!(
            "<figcaption class=\"aw-mermaid-caption\">{}</figcaption>",
            esc(&as_string(Some(c))?)
        ),
        None => String::new(),
    };
    out(
        format!(
            "<figure class=\"aw-mermaid\"><pre data-mermaid=\"true\">{}</pre>{caption}</figure>",
            esc(&source)
        ),
        MERMAID_CSS,
    )
}

// ── markdown ─────────────────────────────────────────────────────────

// JavaScript's `.` ends at four kinds of line break.
static HEADING: LazyLock<regex::Regex> =
    LazyLock::new(|| crate::linear_regex(r"^(#{1,6})\s+([^\n\r\u{2028}\u{2029}]*)$", false));
static BULLET: LazyLock<regex::Regex> =
    LazyLock::new(|| crate::linear_regex(r"^\s*[-*]\s+([^\n\r\u{2028}\u{2029}]*)$", false));
static LINK: LazyLock<regex::Regex> =
    LazyLock::new(|| crate::linear_regex(r"\[([^\]]+)\]\(([^)\s]+)\)", false));
static SAFE_URL: LazyLock<regress::Regex> =
    LazyLock::new(|| crate::js_regex(r"^(https?:|mailto:)", true));
static CODE: LazyLock<regex::Regex> = LazyLock::new(|| crate::linear_regex(r"`([^`]+)`", false));
static BOLD: LazyLock<regex::Regex> =
    LazyLock::new(|| crate::linear_regex(r"\*\*([^*]+)\*\*", false));
static ITALIC: LazyLock<regex::Regex> =
    LazyLock::new(|| crate::linear_regex(r"\*([^*]+)\*", false));

#[allow(clippy::unnecessary_wraps)] // the dispatcher's shape
fn markdown(p: &Params) -> Result<WidgetOut, String> {
    let text = as_string(p.get("text"))?;
    out(
        format!("<div class=\"aw-md\">{}</div>", render_markdown(&text)),
        MD_CSS,
    )
}

fn render_markdown(src: &str) -> String {
    let src = src.replace("\r\n", "\n");
    let mut out: Vec<String> = vec![];
    let (mut in_code, mut code, mut list) = (false, Vec::<&str>::new(), Vec::<String>::new());
    let flush = |list: &mut Vec<String>, out: &mut Vec<String>| {
        if !list.is_empty() {
            out.push(format!("<ul>{}</ul>", list.concat()));
            list.clear();
        }
    };
    for raw in src.split('\n') {
        if raw.starts_with("```") {
            if in_code {
                out.push(format!("<pre><code>{}</code></pre>", esc(&code.join("\n"))));
                code.clear();
                in_code = false;
            } else {
                flush(&mut list, &mut out);
                in_code = true;
            }
            continue;
        }
        if in_code {
            code.push(raw);
            continue;
        }
        if let Some(m) = HEADING.captures(raw) {
            flush(&mut list, &mut out);
            let level = m[1].len();
            out.push(format!("<h{level}>{}</h{level}>", inline(&m[2])));
            continue;
        }
        if let Some(m) = BULLET.captures(raw) {
            list.push(format!("<li>{}</li>", inline(&m[1])));
            continue;
        }
        flush(&mut list, &mut out);
        if js::trim(raw).is_empty() {
            continue;
        }
        out.push(format!("<p>{}</p>", inline(raw)));
    }
    flush(&mut list, &mut out);
    if in_code && !code.is_empty() {
        out.push(format!("<pre><code>{}</code></pre>", esc(&code.join("\n"))));
    }
    out.join("\n")
}

fn inline(raw: &str) -> String {
    use crate::render::replace_all;
    let s = esc(raw);
    let s = replace_all(&LINK, &s, |m, g| {
        let (txt, url) = (g[0].unwrap_or(""), g[1].unwrap_or(""));
        if SAFE_URL.find(url).is_some() {
            format!("<a href=\"{url}\">{txt}</a>")
        } else {
            m.to_owned()
        }
    });
    let s = replace_all(&CODE, &s, |_, g| {
        format!("<code>{}</code>", g[0].unwrap_or(""))
    });
    let s = replace_all(&BOLD, &s, |_, g| {
        format!("<strong>{}</strong>", g[0].unwrap_or(""))
    });
    replace_all(&ITALIC, &s, |_, g| {
        format!("<em>{}</em>", g[0].unwrap_or(""))
    })
}

// ── bar_chart, pie_chart, heatmap ────────────────────────────────────

struct Datum {
    key: String,
    value: f64,
}

/// `normalize` of the bar and pie charts: `{ key|name|label, value|count }`
/// rows (or `valueKey`), keyless and non-numeric rows dropped.
fn data(p: &Params, keep_negative: bool) -> Result<Vec<Datum>, String> {
    let value_key = match p.get("valueKey").filter(|v| js::truthy(v)) {
        Some(k) => Some(js_str(k)?),
        None => None,
    };
    let mut out = vec![];
    for item in as_array(p.get("data")) {
        if !matches!(item, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        let get = |k: &str| super::js_get(item, k).filter(|v| !v.is_null());
        let key = as_string(get("key").or_else(|| get("name")).or_else(|| get("label")))?;
        let raw = match &value_key {
            Some(k) => super::js_get(item, k),
            None => get("value").or_else(|| get("count")),
        };
        let Some(v) = as_number(raw) else { continue };
        if key.is_empty() || (!keep_negative && v < 0.0) {
            continue;
        }
        out.push(Datum { key, value: v });
    }
    Ok(out)
}

/// `Math.round`: halves round toward +∞.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

fn bar_chart(p: &Params) -> Result<WidgetOut, String> {
    let mut points = data(p, true)?;
    if points.is_empty() {
        return empty(p, "No data.");
    }
    let max = points.iter().map(|d| d.value).fold(1.0, f64::max);
    points.sort_by(|a, b| {
        b.value
            .partial_cmp(&a.value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let rows: String = points
        .iter()
        .map(|d| {
            let pct = js_round(d.value / max * 100.0).max(2.0);
            format!(
                "<div class=\"aw-bar-row\">\n          <div class=\"aw-bar-key\">{}</div>\n          <div class=\"aw-bar-track\"><div class=\"aw-bar-fill\" style=\"width:{}%\"></div></div>\n          <div class=\"aw-bar-value\">{}</div>\n        </div>",
                esc(&d.key),
                num(pct),
                esc(&num(d.value))
            )
        })
        .collect();
    out(format!("<div class=\"aw-bar\">{rows}</div>"), BAR_CSS)
}

const PALETTE: [&str; 10] = [
    "#6366f1", "#10b981", "#f59e0b", "#ef4444", "#8b5cf6", "#06b6d4", "#ec4899", "#84cc16",
    "#14b8a6", "#f97316",
];

fn pie_chart(p: &Params) -> Result<WidgetOut, String> {
    let points = data(p, false)?;
    if points.is_empty() {
        return empty(p, "No data.");
    }
    let total: f64 = points.iter().map(|d| d.value).fold(0.0, |s, v| s + v);
    if total == 0.0 {
        return Ok(WidgetOut {
            html: "<p class=\"aw-empty\">All values are zero.</p>".into(),
            css: None,
        });
    }
    let (r, cx, cy) = (50.0, 60.0, 60.0);
    let inner: f64 = if p.get("style").and_then(Value::as_str) == Some("pie") {
        0.0
    } else {
        28.0
    };
    // `Math.cos`/`Math.sin` as V8 computes them (fdlibm), so the coordinates
    // print the same digits.
    let at = |angle: f64, radius: f64| {
        (
            cx + libm::cos(angle) * radius,
            cy + libm::sin(angle) * radius,
        )
    };
    let mut cursor = -PI / 2.0;
    let (mut slices, mut legend) = (String::new(), String::new());
    for (i, d) in points.iter().enumerate() {
        let frac = d.value / total;
        let angle = frac * PI * 2.0;
        let color = PALETTE[i % PALETTE.len()];
        let (x1, y1) = at(cursor, r);
        let (x2, y2) = at(cursor + angle, r);
        let large = i32::from(angle > PI);
        let path = if inner > 0.0 {
            let (xi1, yi1) = at(cursor, inner);
            let (xi2, yi2) = at(cursor + angle, inner);
            format!(
                "M {} {} L {} {} A {r} {r} 0 {large} 1 {} {} L {} {} A {inner} {inner} 0 {large} 0 {} {} Z",
                num(xi1),
                num(yi1),
                num(x1),
                num(y1),
                num(x2),
                num(y2),
                num(xi2),
                num(yi2),
                num(xi1),
                num(yi1)
            )
        } else {
            format!(
                "M {cx} {cy} L {} {} A {r} {r} 0 {large} 1 {} {} Z",
                num(x1),
                num(y1),
                num(x2),
                num(y2)
            )
        };
        slices.push_str(&format!(
            "<path d=\"{path}\" fill=\"{color}\"><title>{}: {} ({}%)</title></path>",
            esc(&d.key),
            num(d.value),
            to_fixed(frac * 100.0, 1.0)?
        ));
        legend.push_str(&format!(
            "<li><span class=\"aw-pie-swatch\" style=\"background:{color}\"></span>{} <span class=\"aw-pie-num\">{}</span></li>",
            esc(&d.key),
            num(d.value)
        ));
        cursor += angle;
    }
    out(
        format!(
            "<div class=\"aw-pie\"><svg viewBox=\"0 0 120 120\" role=\"img\" aria-label=\"pie chart\">{slices}</svg><ul class=\"aw-pie-legend\">{legend}</ul></div>"
        ),
        PIE_CSS,
    )
}

fn heatmap(p: &Params) -> Result<WidgetOut, String> {
    let key = |k: &str, d: &str| -> Result<String, String> {
        match p.get(k) {
            None | Some(Value::Null) => Ok(d.to_owned()),
            Some(v) => js_str(v),
        }
    };
    let (xk, yk, vk) = (key("xKey", "x")?, key("yKey", "y")?, key("valueKey", "v")?);
    let mut points: Vec<(String, String, f64)> = vec![];
    for item in as_array(p.get("data")) {
        if !matches!(item, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        let x = as_string(super::js_get(item, &xk))?;
        let y = as_string(super::js_get(item, &yk))?;
        let Some(v) = as_number(super::js_get(item, &vk)) else {
            continue;
        };
        if x.is_empty() || y.is_empty() {
            continue;
        }
        points.push((x, y, v));
    }
    if points.is_empty() {
        return empty(p, "No data.");
    }
    #[allow(clippy::items_after_statements)]
    fn unique_sorted(values: Vec<&String>) -> Vec<&String> {
        let mut u: Vec<&String> = vec![];
        for v in values {
            if !u.contains(&v) {
                u.push(v);
            }
        }
        u.sort_by(|a, b| locale_compare(a, b, true));
        u
    }
    let xs = unique_sorted(points.iter().map(|p| &p.0).collect());
    let ys = unique_sorted(points.iter().map(|p| &p.1).collect());
    let max = points.iter().map(|p| p.2).fold(1.0, f64::max);
    // `cellMap`, the last point of a cell wins. Keyed by the (x, y) pair, not
    // Node's `${x} ${y}`, which merges ("a b", "c") with ("a", "b c").
    let cell = |x: &str, y: &str| {
        points
            .iter()
            .rev()
            .find(|p| p.0 == x && p.1 == y)
            .map(|p| p.2)
    };
    let mut html = String::from("<div class=\"aw-hm-corner\"></div>");
    for x in &xs {
        html.push_str(&format!("<div class=\"aw-hm-xlabel\">{}</div>", esc(x)));
    }
    for y in &ys {
        html.push_str(&format!("<div class=\"aw-hm-ylabel\">{}</div>", esc(y)));
        for x in &xs {
            match cell(x, y) {
                None => html.push_str(&format!(
                    "<div class=\"aw-hm-cell aw-hm-empty\" title=\"{} × {}: —\"></div>",
                    esc(x),
                    esc(y)
                )),
                Some(v) => html.push_str(&format!(
                    "<div class=\"aw-hm-cell\" style=\"background:rgba(99,102,241,{})\" title=\"{} × {}: {}\"></div>",
                    to_fixed((v / max).max(0.1), 3.0)?,
                    esc(x),
                    esc(y),
                    num(v)
                )),
            }
        }
    }
    out(
        format!(
            "<div class=\"aw-hm\" style=\"grid-template-columns: auto repeat({}, 1fr)\">{html}</div>",
            xs.len()
        ),
        HM_CSS,
    )
}

/// For `crate::hostile`.
#[cfg(test)]
pub(super) fn hostile_input(text: &str) {
    let _ = render_markdown(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value)]
    fn w(id: &str, p: Value) -> Result<WidgetOut, String> {
        run(id, p.as_object().unwrap())
    }

    #[test]
    fn table_picks_columns_and_labels() {
        let o = w("art_widget_table", json!({"rows": [{"pr_title": "<a>", "n": 1}], "columns": ["n", "pr_title"], "columnLabels": {"n": "#"}})).unwrap();
        assert_eq!(
            o.html,
            "<div class=\"aw-table-wrap\"><table class=\"aw-table\"><thead><tr><th>#</th><th>Pr Title</th></tr></thead><tbody><tr><td>1</td><td>&lt;a&gt;</td></tr></tbody></table></div>"
        );
        assert_eq!(
            w("art_widget_table", json!({"rows": []})).unwrap().html,
            "<p class=\"aw-empty\">No rows.</p>"
        );
        assert_eq!(label_for("labels.0.first_name"), "First Name");
    }

    #[test]
    fn list_kpi_mermaid_and_json_tree() {
        let o = w(
            "art_widget_list",
            json!({"items": [{"title": "T", "link": "https://x/?a=1&b", "pubDate": "Mon"}]}),
        )
        .unwrap();
        assert_eq!(
            o.html,
            "<ul class=\"aw-list\"><li><a href=\"https://x/?a=1&amp;b\" class=\"aw-list-title\">T</a><div class=\"aw-list-meta\">Mon</div></li></ul>"
        );
        let k = w(
            "art_widget_kpi_card",
            json!({"value": "12.345", "precision": 1, "unit": "%", "delta": "-3", "label": "Rate"}),
        )
        .unwrap();
        assert_eq!(
            k.html,
            "<div class=\"aw-kpi\"><div class=\"aw-kpi-value\">12.3<span class=\"aw-kpi-unit\">%</span></div><div class=\"aw-kpi-delta neg\">-3</div><div class=\"aw-kpi-label\">Rate</div></div>"
        );
        assert_eq!(
            w("art_widget_mermaid", json!({"source": " "})).unwrap_err(),
            "art_widget_mermaid: `source` is required"
        );
        let j = w(
            "art_widget_json_tree",
            json!({"data": {"a": [1, "x"], "b": {}}}),
        )
        .unwrap();
        assert_eq!(
            j.html,
            "<div class=\"aw-json\"><details class=\"aw-json-node\" open><summary>{2}</summary><div class=\"aw-json-row\"><span class=\"aw-json-key\">a:</span> <details class=\"aw-json-node\"><summary>Array(2)</summary><div class=\"aw-json-row\"><span class=\"aw-json-key\">0:</span> <span class=\"aw-json-num\">1</span></div><div class=\"aw-json-row\"><span class=\"aw-json-key\">1:</span> <span class=\"aw-json-str\">\"x\"</span></div></details></div><div class=\"aw-json-row\"><span class=\"aw-json-key\">b:</span> <span class=\"aw-json-empty\">{}</span></div></details></div>"
        );
    }

    #[test]
    fn markdown_subset() {
        let o = w("art_widget_markdown", json!({"text": "# Hi *there*\n- [a](https://x) and [b](javascript:x)\n- `c` **d**\n\npara <b>\n```\n<x>\n```"})).unwrap();
        assert_eq!(
            o.html,
            "<div class=\"aw-md\"><h1>Hi <em>there</em></h1>\n<ul><li><a href=\"https://x\">a</a> and [b](javascript:x)</li><li><code>c</code> <strong>d</strong></li></ul>\n<p>para &lt;b&gt;</p>\n<pre><code>&lt;x&gt;</code></pre></div>"
        );
    }

    /// Node's output for the same inputs (tsx over src/core/artifacts/toolbox/widgets).
    #[test]
    fn charts_match_node_byte_for_byte() {
        let b = w(
            "art_widget_bar_chart",
            json!({"data": [{"key": "a", "count": 1}, {"name": "b", "value": 4}]}),
        )
        .unwrap();
        assert_eq!(
            b.html,
            "<div class=\"aw-bar\"><div class=\"aw-bar-row\">\n          <div class=\"aw-bar-key\">b</div>\n          <div class=\"aw-bar-track\"><div class=\"aw-bar-fill\" style=\"width:100%\"></div></div>\n          <div class=\"aw-bar-value\">4</div>\n        </div><div class=\"aw-bar-row\">\n          <div class=\"aw-bar-key\">a</div>\n          <div class=\"aw-bar-track\"><div class=\"aw-bar-fill\" style=\"width:25%\"></div></div>\n          <div class=\"aw-bar-value\">1</div>\n        </div></div>"
        );
        let p = w(
            "art_widget_pie_chart",
            json!({"data": [{"key": "a", "value": 1}, {"key": "b", "value": 1}], "style": "pie"}),
        )
        .unwrap();
        assert_eq!(
            p.html,
            "<div class=\"aw-pie\"><svg viewBox=\"0 0 120 120\" role=\"img\" aria-label=\"pie chart\"><path d=\"M 60 60 L 60 10 A 50 50 0 0 1 60 110 Z\" fill=\"#6366f1\"><title>a: 1 (50.0%)</title></path><path d=\"M 60 60 L 60 110 A 50 50 0 0 1 59.99999999999999 10 Z\" fill=\"#10b981\"><title>b: 1 (50.0%)</title></path></svg><ul class=\"aw-pie-legend\"><li><span class=\"aw-pie-swatch\" style=\"background:#6366f1\"></span>a <span class=\"aw-pie-num\">1</span></li><li><span class=\"aw-pie-swatch\" style=\"background:#10b981\"></span>b <span class=\"aw-pie-num\">1</span></li></ul></div>"
        );
        let d = w("art_widget_pie_chart", json!({"data": [{"key": "a", "value": 3}, {"key": "b", "value": 1.5}, {"key": "c", "value": 0.25}]})).unwrap();
        assert_eq!(
            d.html,
            "<div class=\"aw-pie\"><svg viewBox=\"0 0 120 120\" role=\"img\" aria-label=\"pie chart\"><path d=\"M 60 32 L 60 10 A 50 50 0 1 1 23.213804466343433 93.86407858128707 L 39.39973050115232 78.96388400552075 A 28 28 0 1 0 60 32 Z\" fill=\"#6366f1\"><title>a: 3 (63.2%)</title></path><path d=\"M 39.39973050115232 78.96388400552075 L 23.213804466343433 93.86407858128707 A 50 50 0 0 1 43.76502653976577 12.709137914968288 L 50.908414862268835 33.51711723238224 A 28 28 0 0 0 39.39973050115232 78.96388400552075 Z\" fill=\"#10b981\"><title>b: 1.5 (31.6%)</title></path><path d=\"M 50.908414862268835 33.51711723238224 L 43.76502653976577 12.709137914968288 A 50 50 0 0 1 59.99999999999994 10 L 59.99999999999997 32 A 28 28 0 0 0 50.908414862268835 33.51711723238224 Z\" fill=\"#f59e0b\"><title>c: 0.25 (5.3%)</title></path></svg><ul class=\"aw-pie-legend\"><li><span class=\"aw-pie-swatch\" style=\"background:#6366f1\"></span>a <span class=\"aw-pie-num\">3</span></li><li><span class=\"aw-pie-swatch\" style=\"background:#10b981\"></span>b <span class=\"aw-pie-num\">1.5</span></li><li><span class=\"aw-pie-swatch\" style=\"background:#f59e0b\"></span>c <span class=\"aw-pie-num\">0.25</span></li></ul></div>"
        );
        let h = w(
            "art_widget_heatmap",
            json!({"data": [{"x": "d10", "y": "r", "v": 2}, {"x": "d9", "y": "r", "v": 4}]}),
        )
        .unwrap();
        assert_eq!(
            h.html,
            "<div class=\"aw-hm\" style=\"grid-template-columns: auto repeat(2, 1fr)\"><div class=\"aw-hm-corner\"></div><div class=\"aw-hm-xlabel\">d9</div><div class=\"aw-hm-xlabel\">d10</div><div class=\"aw-hm-ylabel\">r</div><div class=\"aw-hm-cell\" style=\"background:rgba(99,102,241,1.000)\" title=\"d9 × r: 4\"></div><div class=\"aw-hm-cell\" style=\"background:rgba(99,102,241,0.500)\" title=\"d10 × r: 2\"></div></div>"
        );
        // ("a b", "c") and ("a", "b c") are distinct cells; a space-joined key merged them.
        let h = w(
            "art_widget_heatmap",
            json!({"data": [{"x": "a b", "y": "c", "v": 1}, {"x": "a", "y": "b c", "v": 2}]}),
        )
        .unwrap();
        assert!(h.html.contains("title=\"a b × c: 1\""), "{}", h.html);
        assert!(h.html.contains("title=\"a × b c: 2\""), "{}", h.html);
        assert_eq!(h.html.matches("aw-hm-empty").count(), 2, "{}", h.html);
    }
}
