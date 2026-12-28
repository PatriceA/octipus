//! A page's data and toolbox output: the data bus (src/core/artifacts/
//! pipeline.ts), the widget renderer and default layout (widget-render.ts),
//! and the embed body and export run of `handleEmbed` / `handleExport`
//! (src/api/routes/artifact-pages.ts).
//!
//! The bus is `{ [source or transform name]: value }`: each source's latest
//! snapshot (`null` without one), then the transforms in `position` order,
//! each over an earlier entry. A failing transform leaves `null` and an
//! error; it never fails the page. A widget's failure is an error block in
//! its slot.
#![allow(clippy::format_push_string, clippy::format_collect)] // HTML is built like Node's template literals; `write!` would add an unreachable fmt::Error path.

use std::sync::LazyLock;

use octipus_models::js;
use serde_json::Value;
use sqlx::PgPool;

use crate::Result;
use crate::render::{builtin_template, render_template};
use crate::toolbox::{self, DEFAULT_LAYOUT_CSS, ExportOut, Family, Params, esc};

/// The data bus. `None` is JavaScript's `undefined` (a transform that
/// yielded nothing): the name is on the bus, its value is not.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataBus {
    entries: Vec<(String, Option<Value>)>,
    /// Transform name → why it is `null`.
    pub errors: Vec<(String, String)>,
}

impl DataBus {
    fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|(n, _)| n == name)
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.as_ref())
    }

    /// `data[name] = value`: a new name is appended, a known one keeps its place.
    fn set(&mut self, name: &str, value: Option<Value>) {
        match self.entries.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value,
            None => self.entries.push((name.to_owned(), value)),
        }
    }

    /// The bus as the object templates and binds read (`undefined` entries
    /// read as missing keys, which every reader treats alike).
    #[must_use]
    pub fn data(&self) -> Value {
        Value::Object(
            self.entries
                .iter()
                .filter_map(|(n, v)| v.clone().map(|v| (n.clone(), v)))
                .collect(),
        )
    }
}

fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str::<Value>(text)
        .map(js::normalize)
        .map_err(|e| crate::Error::Io(std::io::Error::other(e)))
}

fn object(text: &str) -> Result<Params> {
    Ok(match parse_json(text)? {
        Value::Object(o) => o,
        // ponytail: a non-object `params_json` (never written by Node) reads empty.
        _ => Params::new(),
    })
}

/// `buildDataBus`.
///
/// # Errors
/// Database failures.
pub async fn build_data_bus(db: &PgPool, artifact_id: &str) -> Result<DataBus> {
    let mut bus = DataBus::default();
    let mut previous: Vec<(String, Value)> = vec![];
    // `listSources` has no order in Node either.
    let sources: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, name FROM artifact_data_sources WHERE artifact_id = $1::uuid",
    )
    .bind(artifact_id)
    .fetch_all(db)
    .await?;
    for (id, name) in sources {
        let recent: Vec<String> = sqlx::query_scalar(
            "SELECT payload_json::text FROM artifact_data_snapshots WHERE source_id = $1::uuid
             ORDER BY captured_at DESC LIMIT 2",
        )
        .bind(&id)
        .fetch_all(db)
        .await?;
        let latest = recent.first().map(|p| parse_json(p)).transpose()?;
        bus.set(&name, Some(latest.unwrap_or(Value::Null)));
        if let Some(p) = recent.get(1) {
            previous.push((name, parse_json(p)?));
        }
    }
    let transforms: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT name, tool_id, input_name, params_json::text FROM artifact_transforms
         WHERE artifact_id = $1::uuid ORDER BY position, created_at",
    )
    .bind(artifact_id)
    .fetch_all(db)
    .await?;
    for (name, tool_id, input, params) in transforms {
        let refusal = if bus.has(&name) {
            Some(format!(
                "transform name \"{name}\" collides with an upstream source"
            ))
        } else {
            match toolbox::family(&tool_id) {
                None => Some(format!("unknown transform tool \"{tool_id}\"")),
                Some(Family::Transform) if !bus.has(&input) => {
                    Some(format!("input \"{input}\" not found in data bus"))
                }
                Some(Family::Transform) => None,
                Some(f) => Some(format!(
                    "tool \"{tool_id}\" is a {}, expected transform",
                    f.as_str()
                )),
            }
        };
        let outcome = if let Some(e) = refusal {
            Err(e)
        } else {
            let prev = previous.iter().find(|(n, _)| *n == input).map(|(_, v)| v);
            toolbox::run_transform(&tool_id, &object(&params)?, bus.get(&input), prev).inspect_err(
                |e| {
                    tracing::error!(
                        artifact_id,
                        transform = name,
                        tool_id,
                        error = e,
                        "artifact.pipeline.transform_failed"
                    );
                },
            )
        };
        match outcome {
            Ok(v) => bus.set(&name, v),
            Err(e) => {
                bus.set(&name, Some(Value::Null));
                bus.errors.push((name, e));
            }
        }
    }
    Ok(bus)
}

/// `WidgetRenderResult`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Widgets {
    /// Slot → rendered HTML (or its error block), in widget order.
    pub by_slot: Vec<(String, String)>,
    /// Every distinct stylesheet, `\n`-joined.
    pub css: String,
    /// Slot → error message.
    pub errors: Vec<(String, String)>,
}

struct WidgetRow {
    slot: String,
    tool_id: String,
    bind: String,
    params: String,
}

async fn list_widgets(db: &PgPool, artifact_id: &str) -> Result<Vec<WidgetRow>> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT slot, tool_id, bind_json::text, params_json::text FROM artifact_widgets
         WHERE artifact_id = $1::uuid ORDER BY position, created_at",
    )
    .bind(artifact_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(slot, tool_id, bind, params)| WidgetRow {
            slot,
            tool_id,
            bind,
            params,
        })
        .collect())
}

/// `{ ...params_json, ...binds }`, each bind's path resolved on `data`. A
/// path that misses (`undefined`) drops the key, which the tools read alike.
///
/// # Errors
/// A bind path that is not a string (`expr.split` throws in Node).
fn bound(params: &str, bind: &str, data: &Value) -> Result<std::result::Result<Params, String>> {
    let mut p = object(params)?;
    for (name, expr) in object(bind)? {
        let Value::String(expr) = expr else {
            return Ok(Err("expr.split is not a function".into()));
        };
        match crate::render::resolve_path(data, &expr) {
            Some(v) => {
                p.insert(name, v.clone());
            }
            None => {
                p.remove(&name);
            }
        }
    }
    Ok(Ok(p))
}

fn error_block(slot: &str, message: &str) -> String {
    format!(
        "<div class=\"aw-slot aw-slot-error\" data-slot=\"{s}\">\n    <strong>Widget \"{s}\" failed</strong>\n    <p>{}</p>\n  </div>",
        esc(message),
        s = esc(slot)
    )
}

/// `renderWidgets`.
///
/// # Errors
/// Database failures, and a non-string bind path (a 500 in Node too).
pub async fn render_widgets(db: &PgPool, artifact_id: &str, data: &Value) -> Result<Widgets> {
    let mut out = Widgets::default();
    let mut css: Vec<&'static str> = vec![];
    for w in list_widgets(db, artifact_id).await? {
        let rendered = match toolbox::family(&w.tool_id) {
            None => Err(format!("unknown widget tool \"{}\"", w.tool_id)),
            Some(Family::Widget) => match bound(&w.params, &w.bind, data)? {
                Ok(params) => toolbox::run_widget(&w.tool_id, &params),
                Err(e) => return Err(crate::Error::Io(std::io::Error::other(e))),
            },
            Some(f) => Err(format!("wrong family: {}", f.as_str())),
        };
        let html = match rendered {
            Ok(o) => {
                if let Some(c) = o.css.filter(|c| !css.contains(c)) {
                    css.push(c);
                }
                format!(
                    "<div class=\"aw-slot\" data-slot=\"{}\">{}</div>",
                    esc(&w.slot),
                    o.html
                )
            }
            Err(e) => {
                tracing::error!(
                    artifact_id,
                    slot = w.slot,
                    tool_id = w.tool_id,
                    error = e,
                    "artifact.widget.render_failed"
                );
                // The block shows Node's message; a wrong family's is longer
                // than the error it records.
                let shown = match toolbox::family(&w.tool_id) {
                    Some(f) if f != Family::Widget => {
                        format!(
                            "tool \"{}\" is a {}, expected widget",
                            w.tool_id,
                            f.as_str()
                        )
                    }
                    _ => e.clone(),
                };
                out.errors.push((w.slot.clone(), e));
                error_block(&w.slot, &shown)
            }
        };
        match out.by_slot.iter_mut().find(|(s, _)| *s == w.slot) {
            Some(slot) => slot.1 = html,
            None => out.by_slot.push((w.slot, html)),
        }
    }
    out.css = css.join("\n");
    Ok(out)
}

/// `WIDGET_SLOT_RE`.
fn plain_slot(slot: &str) -> bool {
    !slot.is_empty()
        && slot
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `renderDefaultLayout`: a 4-column grid of the widgets, each cell a
/// placeholder resolved after the template pass.
///
/// # Errors
/// Database failures.
pub async fn render_default_layout(
    db: &PgPool,
    artifact_id: &str,
    by_slot: &[(String, String)],
) -> Result<String> {
    let widgets = list_widgets(db, artifact_id).await?;
    if widgets.is_empty() {
        return Ok(String::new());
    }
    let mut cells = String::new();
    for w in widgets {
        let span = span(object(&w.params)?.get("span"));
        let html = if plain_slot(&w.slot) {
            format!("<x-widget id=\"{}\"/>", w.slot)
        } else {
            by_slot
                .iter()
                .find(|(s, _)| *s == w.slot)
                .map(|(_, h)| h.clone())
                .unwrap_or_default()
        };
        cells.push_str(&format!(
            "<div class=\"aw-cell\" style=\"grid-column: span {}\">{html}</div>",
            toolbox::num(span.clamp(1.0, 4.0))
        ));
    }
    Ok(format!("<div class=\"aw-grid\">{cells}</div>"))
}

/// `Number(params_json.span ?? 1) || 1`.
fn span(v: Option<&Value>) -> f64 {
    let n = match v {
        None | Some(Value::Null) => 1.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        // ponytail: `Number([n])` is n; any other array or object is NaN.
        Some(Value::Array(a)) if a.is_empty() => 0.0,
        Some(_) => f64::NAN,
    };
    if n == 0.0 || n.is_nan() { 1.0 } else { n }
}

static X_WIDGET: LazyLock<regex::Regex> = LazyLock::new(|| {
    crate::linear_regex(
        r#"<x-widget\s+id=["']([a-zA-Z0-9_-]+)["']\s*(?:\/|><\/x-widget)>"#,
        false,
    )
});

/// `resolveWidgetTags`: each `<x-widget id="slot"/>` (or `…></x-widget>`)
/// of a rendered slot replaced by its HTML; unknown slots stay.
#[must_use]
pub fn resolve_widget_tags(template: &str, by_slot: &[(String, String)]) -> String {
    crate::render::replace_all(&X_WIDGET, template, |m, g| {
        let slot = g[0].unwrap_or("");
        by_slot
            .iter()
            .find(|(s, _)| s == slot)
            .map_or_else(|| m.to_owned(), |(_, h)| h.clone())
    })
}

/// The embed's body and stylesheet.
#[derive(Debug)]
pub struct EmbedRender {
    /// The rendered template; `Err` is Node's `Render error` (500).
    pub body: Result<String>,
    /// `ARTIFACT_BASE_CSS`, the widgets' CSS, the version's CSS, trimmed.
    pub css: String,
}

/// The body of `handleEmbed`: bus, widgets, template (the version's, else
/// the default layout when there are widgets, else the type's built-in),
/// rendered with the widgets spliced in after the template pass.
///
/// # Errors
/// Database failures, and a non-string bind path.
pub async fn render_embed(
    db: &PgPool,
    artifact_id: &str,
    kind: &str,
    title: &str,
    version: Option<(&str, &str)>,
) -> Result<EmbedRender> {
    let bus = build_data_bus(db, artifact_id).await?;
    let data = bus.data();
    let widgets = render_widgets(db, artifact_id, &data).await?;
    let has_widgets = !widgets.by_slot.is_empty();
    let layout = if has_widgets {
        render_default_layout(db, artifact_id, &widgets.by_slot).await?
    } else {
        String::new()
    };
    let (base_template, version_css) = version.unwrap_or(("", ""));
    let template = if !base_template.is_empty() {
        base_template
    } else if has_widgets {
        &layout
    } else {
        builtin_template(kind)
            .or_else(|| builtin_template("dashboard"))
            .unwrap_or_default()
    };
    let widget_css = if has_widgets {
        format!("{DEFAULT_LAYOUT_CSS}\n{}", widgets.css)
    } else {
        String::new()
    };
    let css = js::trim(&format!(
        "{}\n{widget_css}\n{version_css}",
        *crate::page::ARTIFACT_BASE_CSS
    ))
    .to_owned();
    let body = render_template(template, &data, Some(title))
        .map(|b| resolve_widget_tags(&b, &widgets.by_slot));
    Ok(EmbedRender { body, css })
}

/// The outcome of `handleExport` past authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportRun {
    /// No export with that public id on the artifact (404).
    NotFound,
    /// The row names no export tool (500 `Export tool not registered`).
    UnknownTool,
    /// The tool failed or returned no body (500 `Export failed`).
    Failed(String),
    Done(ExportOut),
}

/// `handleExport` from the export lookup on: the bus, the binds and the tool.
///
/// # Errors
/// Database failures.
pub async fn run_export(db: &PgPool, artifact_id: &str, export_id: &str) -> Result<ExportRun> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT tool_id, params_json::text, bind_json::text FROM artifact_exports
         WHERE artifact_id = $1::uuid AND export_id = $2 LIMIT 1",
    )
    .bind(artifact_id)
    .bind(export_id)
    .fetch_optional(db)
    .await?;
    let Some((tool_id, params, bind)) = row else {
        return Ok(ExportRun::NotFound);
    };
    if toolbox::family(&tool_id) != Some(Family::Export) {
        tracing::error!(
            artifact_id,
            export_id,
            tool_id,
            "artifact.export.unknown_tool"
        );
        return Ok(ExportRun::UnknownTool);
    }
    let bus = build_data_bus(db, artifact_id).await?;
    let outcome = match bound(&params, &bind, &bus.data())? {
        Ok(p) => toolbox::run_export(&tool_id, &p)
            .and_then(|o| o.ok_or_else(|| "export tool returned no `body` string".to_owned())),
        Err(e) => Err(e),
    };
    Ok(match outcome {
        Ok(o) => ExportRun::Done(o),
        Err(e) => {
            tracing::error!(artifact_id, export_id, error = e, "artifact.export.failed");
            ExportRun::Failed(e)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widget_tags_resolve_known_slots_only() {
        let slots = vec![("a".to_owned(), "<b>A</b>".to_owned())];
        assert_eq!(
            resolve_widget_tags(
                "<x-widget id=\"a\"/> <x-widget id='a'></x-widget> <x-widget id=\"z\"/>",
                &slots
            ),
            "<b>A</b> <b>A</b> <x-widget id=\"z\"/>"
        );
    }

    #[test]
    fn bus_keeps_insertion_order_and_undefined_names() {
        let mut bus = DataBus::default();
        bus.set("s", Some(Value::Null));
        bus.set("t", None);
        bus.set("s", Some(Value::from(1)));
        assert!(bus.has("t"));
        assert_eq!(bus.data(), serde_json::json!({"s": 1}));
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact small integers
    fn span_reads_like_number() {
        assert_eq!(span(None), 1.0);
        assert_eq!(span(Some(&Value::from("2"))), 2.0);
        assert_eq!(span(Some(&Value::from(0))), 1.0);
        assert_eq!(span(Some(&Value::from(9))), 9.0);
        assert_eq!(span(Some(&serde_json::json!({}))), 1.0);
        assert_eq!(
            error_block("s<", "m&"),
            "<div class=\"aw-slot aw-slot-error\" data-slot=\"s&lt;\">\n    <strong>Widget \"s&lt;\" failed</strong>\n    <p>m&amp;</p>\n  </div>"
        );
    }
}
