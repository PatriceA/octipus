//! `src/core/artifacts/render.ts`: the server-side template renderer
//! (`{{ data.<source>.<path> }}` and `{{#each …}}…{{/each}}`), value
//! escaping, the render-time sanitizer and the author-time extraction of a
//! template's own JS into one bundle source.
//!
//! The patterns are Node's, run by `regress` with ECMAScript semantics, so a
//! template splits, strips and expands the same way in both backends
//! (`tests/artifacts_parity.rs`).

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::LazyLock;

use octipus_models::js;
use regress::Regex;

use crate::{Error, Result};
use serde_json::{Map, Value};

fn re(pattern: &str, flags: &str) -> Regex {
    crate::js_regex(pattern, flags == "i")
}

fn linear(pattern: &str, flags: &str) -> regex::Regex {
    crate::linear_regex(pattern, flags == "i")
}

/// A `<script>` element through `</script`+space+`>` or end of input.
static SCRIPT_BLOCK_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| linear(r"<script\b[\s\S]*?(?:<\/script\s*>|$)", "i"));
/// An `on<event>=` attribute after whitespace, `/` or a closing quote.
static SANITIZE_HANDLER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    linear(
        r#"([\s/"'])on[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>"'=<`]*)"#,
        "i",
    )
});
static SCRIPT_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| linear(r"<script\b([^>]*)>([\s\S]*?)(?:<\/script>|$)", "i"));
static HANDLER_ATTR_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    linear(
        r#"[\s/]on([a-z]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#,
        "i",
    )
});
static JS_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?:|module|text\/javascript|application\/javascript|text\/ecmascript|application\/ecmascript)$",
        "i",
    )
});
static TYPE_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"\btype\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#, "i"));
static SRC_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\bsrc\s*=", "i"));
static EXPR_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| linear(r"\{\{\s*([^#/][^}]*?)\s*\}\}", ""));
static EACH_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| linear(r"\{\{#each\s+([^}]+?)\s*\}\}([\s\S]*?)\{\{\/each\}\}", ""));

const BIND_HELPER: &str = "function __octiBind(id, ev, fn) {
  var els = document.querySelectorAll('[data-octi-h=\"' + id + '\"]');
  for (var i = 0; i < els.length; i++) els[i].addEventListener(ev, fn);
}";

/// Gets the range of a match and its groups.
type Matched<'f, 's> = dyn FnMut(Range<usize>, &[Option<&'s str>]) + 'f;

/// Either kind of pattern, for [`replace_all`].
pub(crate) trait Pattern {
    /// Every match in order: its range and its groups.
    fn each<'s>(&self, s: &'s str, f: &mut Matched<'_, 's>);
}

impl Pattern for LazyLock<Regex> {
    fn each<'s>(&self, s: &'s str, f: &mut Matched<'_, 's>) {
        for m in self.find_iter(s) {
            let groups: Vec<_> = m.groups().skip(1).map(|g| g.map(|r| &s[r])).collect();
            f(m.range(), &groups);
        }
    }
}

impl Pattern for LazyLock<regex::Regex> {
    fn each<'s>(&self, s: &'s str, f: &mut Matched<'_, 's>) {
        for c in self.captures_iter(s) {
            let groups: Vec<_> = c.iter().skip(1).map(|g| g.map(|g| g.as_str())).collect();
            f(c.get_match().range(), &groups);
        }
    }
}

/// `s.replace(re /g, fn)`: `f` gets the match and its capture groups.
pub(crate) fn replace_all(
    re: &impl Pattern,
    s: &str,
    mut f: impl FnMut(&str, &[Option<&str>]) -> String,
) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    re.each(s, &mut |range, groups| {
        out.push_str(&s[last..range.start]);
        out.push_str(&f(&s[range.clone()], groups));
        last = range.end;
    });
    out.push_str(&s[last..]);
    out
}

/// `String(value)` for a JSON value. Fails where JavaScript throws: an
/// object with an own `toString` key (a JSON value is never callable, and the
/// inherited `valueOf` returns the object), also inside arrays.
pub(crate) fn js_string(v: &Value) -> Result<String> {
    Ok(match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // Array.prototype.join: null and undefined elements are empty.
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    Ok(String::new())
                } else {
                    js_string(x)
                }
            })
            .collect::<Result<Vec<_>>>()?
            .join(","),
        Value::Object(o) if o.contains_key("toString") => return Err(Error::NoPrimitive),
        Value::Object(_) => "[object Object]".into(),
    })
}

/// `escapeHtml`: the five HTML specials; `None`/null is empty.
///
/// # Errors
/// [`Error::NoPrimitive`] where `String(value)` throws.
pub fn escape_html(value: Option<&Value>) -> Result<String> {
    let Some(v) = value.filter(|v| !v.is_null()) else {
        return Ok(String::new());
    };
    Ok(js_string(v)?
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;"))
}

/// `escapeTemplateValue`: the HTML specials by name, and whitespace, `` ` ``,
/// `=`, `/` and braces as numeric references, so a value is one opaque run
/// of text in any position.
///
/// # Errors
/// [`Error::NoPrimitive`] where `String(value)` throws.
pub fn escape_template_value(value: Option<&Value>) -> Result<String> {
    let Some(v) = value.filter(|v| !v.is_null()) else {
        return Ok(String::new());
    };
    let s = js_string(v)?;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '`' | '=' | '/' | '{' | '}' => {
                let _ = write!(out, "&#{};", u32::from(c));
            }
            c if js::js_space(c) => {
                let _ = write!(out, "&#{};", u32::from(c));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// `sanitizeTemplate`: strip `<script>` blocks and `on*=` handlers until the
/// string stops changing (a removal can reassemble a match). Nothing is left of
/// one that hides more in itself than anybody writes: each level is a pass.
#[must_use]
pub fn sanitize_template(html: &str) -> String {
    let mut out = html.to_owned();
    for _ in 0..100 {
        let stripped = replace_all(&SCRIPT_BLOCK_RE, &out, |_, _| String::new());
        // A whitespace separator goes with the attribute; a quote or `/` stays.
        let next = replace_all(&SANITIZE_HANDLER_RE, &stripped, |_, g| {
            let sep = g[0].unwrap_or("");
            if sep.chars().any(js::js_space) {
                String::new()
            } else {
                sep.to_owned()
            }
        });
        if next == out {
            return out;
        }
        out = next;
    }
    String::new()
}

/// `extractInteractiveScript`'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedScript {
    /// Template with `<script>` removed and `on*=` rewritten to `data-octi-h`.
    pub template: String,
    /// Concatenated JS plus generated handler bindings; empty when none.
    pub source: String,
    /// Things silently dropped, for the caller to surface.
    pub warnings: Vec<String>,
}

fn script_type_of(attrs: &str) -> String {
    let t = TYPE_ATTR_RE.find(attrs).map_or("", |m| {
        m.groups()
            .skip(1)
            .find_map(|g| g.map(|r| &attrs[r]))
            .unwrap_or("")
    });
    js::trim(t).to_owned()
}

/// A `type` reduced to MIME characters (at most 40) for quoting in a warning.
fn safe_type_label(t: &str) -> String {
    let label: String = t
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "/+._-".contains(*c))
        .take(40)
        .collect();
    if label.is_empty() {
        "unknown".into()
    } else {
        label
    }
}

/// HTML-attribute decode, as the browser does before running the value as JS.
fn decode_attr(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn json_str(s: &str) -> String {
    Value::from(s).to_string()
}

/// `extractInteractiveScript`: lift inline `<script>` bodies and `on*=`
/// handlers out of a template into one bundle source; handlers become
/// `data-octi-h` markers bound by generated `addEventListener` calls.
#[must_use]
pub fn extract_interactive_script(html: &str) -> ExtractedScript {
    let mut warnings = Vec::new();
    let mut scripts: Vec<String> = Vec::new();

    let template = replace_all(&SCRIPT_RE, html, |_, g| {
        let attrs = g[0].unwrap_or("");
        let body = g[1].unwrap_or("");
        if SRC_ATTR_RE.find(attrs).is_some() {
            warnings.push(
                "A `<script src=\"…\">` was dropped — an artifact may only run its own inline JS (no third-party scripts). Inline the code instead.".into(),
            );
            return String::new();
        }
        let t = script_type_of(attrs);
        if JS_TYPE_RE.find(&t).is_none() {
            warnings.push(format!(
                "A script block of type {} was dropped — only JavaScript is supported, and feeding a non-JS block to the bundler would break every other script on the page. Put the data in the markup or in a data source instead.",
                safe_type_label(&t)
            ));
            return String::new();
        }
        scripts.push(body.to_owned());
        String::new()
    });

    let mut bindings: Vec<String> = Vec::new();
    let template = replace_all(&HANDLER_ATTR_RE, &template, |_, g| {
        let event = g[0].unwrap_or("");
        let code = decode_attr(g[1].or(g[2]).or(g[3]).unwrap_or(""));
        let id = format!("h{}", bindings.len());
        bindings.push(format!(
            "__octiBind({}, {}, function (event) {{\n{code}\n}});",
            json_str(&id),
            json_str(event)
        ));
        format!(" data-octi-h=\"{id}\"")
    });

    if scripts.is_empty() && bindings.is_empty() {
        return ExtractedScript {
            template: html.to_owned(),
            source: String::new(),
            warnings,
        };
    }

    let helper = if bindings.is_empty() { "" } else { BIND_HELPER };
    let source = [
        scripts.join("\n;\n"),
        helper.to_owned(),
        bindings.join("\n"),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    ExtractedScript {
        template,
        source,
        warnings,
    }
}

/// `Number(part)` as an index of an array of `len` elements.
pub(crate) fn array_index(part: &str, len: usize) -> Option<usize> {
    let n = js::string_to_number(part)?;
    // Any integral value below `len` is exact in f64 (len < 2^53).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let ok = n.fract() == 0.0 && n >= 0.0 && n < len as f64;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    ok.then_some(n as usize)
}

/// `resolvePath`: a dotted path on `root`; numeric parts index arrays.
///
/// ponytail: own properties only. Node also reaches `Object.prototype`
/// (`{{data.x.constructor}}` renders `function Object() { [native code] }`);
/// emulate it when a template is seen relying on that.
pub(crate) fn resolve_path<'a>(root: &'a Value, expr: &str) -> Option<&'a Value> {
    let mut cur = root;
    for part in expr.split('.').map(js::trim).filter(|p| !p.is_empty()) {
        cur = match cur {
            Value::Array(a) => a.get(array_index(part, a.len())?)?,
            Value::Object(o) => o.get(part)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// `renderTemplate`: sanitize, expand `{{#each}}` blocks then expressions,
/// sanitize again. `data` is the snapshot payload per source name.
///
/// # Errors
/// [`Error::NoPrimitive`] where Node's `String(value)` throws on a value.
pub fn render_template(template: &str, data: &Value, title: Option<&str>) -> Result<String> {
    let mut root = Map::new();
    root.insert("data".into(), data.clone());
    if let Some(t) = title {
        root.insert("title".into(), Value::from(t));
    }
    let root = Value::Object(root);
    Ok(sanitize_template(&expand_template(
        &sanitize_template(template),
        &root,
    )?))
}

fn expand_template(safe: &str, root: &Value) -> Result<String> {
    // `replace_all` callbacks cannot fail; the first error is kept and
    // returned, as Node's throw aborts the whole render.
    let failed = std::cell::Cell::new(None);
    let escape = |v: Option<&Value>| {
        escape_template_value(v).unwrap_or_else(|e| {
            failed.set(Some(e));
            String::new()
        })
    };
    let with_each = replace_all(&EACH_RE, safe, |_, g| {
        let Some(Value::Array(list)) = resolve_path(root, js::trim(g[0].unwrap_or(""))) else {
            return String::new();
        };
        let body = g[1].unwrap_or("");
        list.iter()
            .map(|item| {
                let this = Value::Object(Map::from_iter([("this".to_owned(), item.clone())]));
                replace_all(&EXPR_RE, body, |_, e| {
                    let trimmed = js::trim(e[0].unwrap_or(""));
                    if trimmed == "this" {
                        escape(Some(item))
                    } else if trimmed.starts_with("this.") {
                        escape(resolve_path(&this, trimmed))
                    } else {
                        escape(resolve_path(root, trimmed))
                    }
                })
            })
            .collect()
    });
    let out = replace_all(&EXPR_RE, &with_each, |_, e| {
        escape(resolve_path(root, js::trim(e[0].unwrap_or(""))))
    });
    failed.into_inner().map_or(Ok(out), Err)
}

/// `BUILTIN_TEMPLATES`: the legacy phase-1 fallbacks (do not extend).
#[must_use]
pub fn builtin_template(name: &str) -> Option<&'static str> {
    match name {
        "dashboard" => Some(
            "<section class=\"artifact-dashboard\">
  <h1>{{title}}</h1>
  <pre data-bind=\"default\">{{data.default}}</pre>
</section>",
        ),
        "news" => Some(
            "<section class=\"artifact-news\">
  <h1>{{title}}</h1>
  <ul>
    {{#each data.feed.items}}
      <li><a href=\"{{this.link}}\">{{this.title}}</a><br><small>{{this.pubDate}}</small><p>{{this.summary}}</p></li>
    {{/each}}
  </ul>
</section>",
        ),
        "table" => Some(
            "<section class=\"artifact-table\">
  <h1>{{title}}</h1>
  <table>
    <tbody>
      {{#each data.rows}}
        <tr><td>{{this}}</td></tr>
      {{/each}}
    </tbody>
  </table>
</section>",
        ),
        _ => None,
    }
}

/// One `renderRssFeed` item.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RssItem {
    pub title: String,
    pub link: String,
    pub pub_date: Option<String>,
    pub summary: Option<String>,
}

/// `renderRssFeed`: an RSS 2.0 document.
#[must_use]
pub fn render_rss_feed(title: &str, link: &str, items: &[RssItem]) -> String {
    let x = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let items = items
        .iter()
        .map(|it| {
            let date = it
                .pub_date
                .as_deref()
                .filter(|d| !d.is_empty())
                .map_or(String::new(), |d| format!("<pubDate>{}</pubDate>", x(d)));
            format!(
                "<item>\n  <title>{}</title>\n  <link>{}</link>\n  {date}\n  <description>{}</description>\n</item>",
                x(&it.title),
                x(&it.link),
                x(it.summary.as_deref().unwrap_or(""))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rss version=\"2.0\"><channel>\n<title>{}</title>\n<link>{}</link>\n{items}\n</channel></rss>",
        x(title),
        x(link)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patterns_compile() {
        for r in [&JS_TYPE_RE, &TYPE_ATTR_RE, &SRC_ATTR_RE] {
            LazyLock::force(r);
        }
        for r in [
            &SCRIPT_BLOCK_RE,
            &SANITIZE_HANDLER_RE,
            &SCRIPT_RE,
            &HANDLER_ATTR_RE,
            &EXPR_RE,
            &EACH_RE,
        ] {
            LazyLock::force(r);
        }
    }

    #[test]
    fn reassembled_script_is_removed() {
        assert_eq!(
            sanitize_template("<p>a<script>x</script >b<script>y"),
            "<p>ab"
        );
        let hidden = |n: usize| {
            let (open, close) = ("<scr".repeat(n), "ipt></script>".repeat(n));
            format!("a{open}<script></script>{close}")
        };
        assert_eq!(sanitize_template(&hidden(50)), "a");
        assert_eq!(sanitize_template(&hidden(5_000)), "");
        // A space for one regex engine and none for the other.
        assert_eq!(sanitize_template("<script>\u{85}a()</script>b"), "b");
        assert_eq!(
            sanitize_template(r#"<img src="x"onerror=go()>"#),
            r#"<img src="x">"#
        );
    }

    #[test]
    fn values_are_one_opaque_run() {
        let out = render_template(
            "<p title={{data.t}}>{{data.t}}</p>",
            &json!({"t": "a b=c"}),
            None,
        )
        .unwrap();
        assert_eq!(out, "<p title=a&#32;b&#61;c>a&#32;b&#61;c</p>");
        assert_eq!(
            escape_template_value(Some(&json!([1, null, [2.5, true]]))).unwrap(),
            "1,,2.5,true"
        );
        assert_eq!(
            escape_template_value(Some(&json!({"a": 1}))).unwrap(),
            "[object&#32;Object]"
        );
    }

    #[test]
    fn own_to_string_key_throws_like_node() {
        for v in [json!({"toString": "x"}), json!([1, [{"toString": null}]])] {
            assert!(matches!(escape_html(Some(&v)), Err(Error::NoPrimitive)));
        }
        // `valueOf` alone is fine: the inherited `toString` answers first.
        assert_eq!(
            escape_html(Some(&json!({"valueOf": 1}))).unwrap(),
            "[object Object]"
        );
        let r = render_template(
            "{{#each data.l}}{{this}}{{/each}}",
            &json!({"l": [1, {"toString": 2}]}),
            None,
        );
        assert_eq!(
            r.unwrap_err().to_string(),
            "Cannot convert object to primitive value"
        );
    }

    #[test]
    fn handlers_become_bindings() {
        let ex = extract_interactive_script(
            r#"<button onclick="go(&quot;x&quot;)">Go</button><script>function go(){}</script>"#,
        );
        assert_eq!(ex.template, r#"<button data-octi-h="h0">Go</button>"#);
        assert!(ex.source.starts_with("function go(){}\n"));
        assert!(
            ex.source
                .ends_with("__octiBind(\"h0\", \"click\", function (event) {\ngo(\"x\")\n});")
        );
    }
}
