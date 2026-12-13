//! The collectors (src/core/artifacts/toolbox/collectors/*.ts) and
//! `dispatchCollector`: a `toolbox` data source's fetch.
//!
//! Every URL is model-chosen, so each goes through the SSRF guard with the
//! caller's egress judgement on every hop ([`HopCheck`], `fetchGuarded`).
//! `art_collect_octipus_tool` and `art_collect_mcp` run an agent tool or an
//! external MCP server's tool as the source's principal: the agent tool
//! registry and the MCP bridge are not in this crate, so past their own
//! parameter checks they report [`Collected::NeedsAgentRuntime`] and the
//! caller hands the refresh to the process that has them.

use std::sync::LazyLock;

use octipus_models::js;
use octipus_models::ssrf::{self, HopCheck, Request};
use reqwest::header::CONTENT_TYPE;
use serde_json::{Map, Value, json};

use super::{Family, Params, family, js_str};
use crate::repository::assert_no_credential_templates;

/// A collector's outcome.
#[derive(Debug, Clone, PartialEq)]
pub enum Collected {
    /// The snapshot payload (`null` where Node's is `undefined`).
    Payload(Value),
    /// A tool or MCP call that only the agent runtime can make.
    NeedsAgentRuntime,
}

/// `dispatchCollector`: the registered collector `tool_id` with `params`.
///
/// # Errors
/// An unknown id, another family's tool, or the collector's own failure.
pub async fn dispatch(
    tool_id: &str,
    params: &Value,
    check: &HopCheck<'_>,
) -> Result<Collected, String> {
    match family(tool_id) {
        None => Err(format!(
            "toolbox: collector \"{tool_id}\" is not registered"
        )),
        Some(Family::Collect) => {
            let empty = Map::new();
            collect(tool_id, params.as_object().unwrap_or(&empty), check).await
        }
        Some(f) => Err(format!(
            "toolbox: \"{tool_id}\" is a {} tool, not a collector",
            f.as_str()
        )),
    }
}

/// Whether a collector call needs the agent runtime (see the module docs):
/// the checks before the call pass.
#[must_use]
pub fn needs_agent_runtime(tool_id: &str, params: &Value) -> bool {
    let truthy = |k: &str| params.get(k).is_some_and(js::truthy);
    match tool_id {
        "art_collect_octipus_tool" => truthy("tool"),
        "art_collect_mcp" => truthy("server") && truthy("tool"),
        _ => false,
    }
}

async fn collect(id: &str, p: &Params, check: &HopCheck<'_>) -> Result<Collected, String> {
    let truthy = |k: &str| p.get(k).is_some_and(js::truthy);
    let payload = match id {
        "art_collect_http_json" => http_json(p, check).await?,
        "art_collect_http_text" => http_text(p, check).await?,
        "art_collect_rss" => rss(p, check).await?,
        "art_collect_html_scrape" => html_scrape(p, check).await?,
        "art_collect_octipus_tool" if !truthy("tool") => {
            return Err("art_collect_octipus_tool: missing `tool`".into());
        }
        "art_collect_mcp" if !truthy("server") || !truthy("tool") => {
            return Err("art_collect_mcp: missing `server` or `tool`".into());
        }
        _ => return Ok(Collected::NeedsAgentRuntime),
    };
    Ok(Collected::Payload(payload))
}

/// `String(value)` of a parameter (`undefined` when missing).
fn js_string_of(v: Option<&Value>) -> Result<String, String> {
    v.map_or_else(|| Ok("undefined".into()), js_str)
}

/// `resolveVaultHeaders(params.headers ?? {})`: refused when one holds a
/// vault template, else the headers as `fetch` sends them.
fn headers(p: &Params) -> Result<Vec<(String, String)>, String> {
    let Some(Value::Object(h)) = p.get("headers") else {
        return Ok(vec![]);
    };
    assert_no_credential_templates(std::iter::empty::<&str>(), Some(&Value::Object(h.clone())))
        .map_err(|e| e.to_string())?;
    h.iter().map(|(k, v)| Ok((k.clone(), js_str(v)?))).collect()
}

fn require_url(p: &Params, tool: &str) -> Result<String, String> {
    if !p.get("url").is_some_and(js::truthy) {
        return Err(format!("art_collect_{tool}: missing `url`"));
    }
    js_string_of(p.get("url"))
}

async fn fetch(
    url: &str,
    req: &Request,
    check: &HopCheck<'_>,
) -> Result<reqwest::Response, String> {
    ssrf::fetch_guarded_response_with(
        url,
        req,
        5,
        &ssrf::system_resolve,
        ssrf::is_private_ip,
        check,
    )
    .await
}

/// `http <status>: <statusText>` of a failed response.
// ponytail: the canonical reason phrase; Node shows the server's own.
fn status_error(prefix: &str, res: &reqwest::Response) -> String {
    let s = res.status();
    format!(
        "{prefix} {}: {}",
        s.as_u16(),
        s.canonical_reason().unwrap_or("")
    )
}

async fn text_of(res: reqwest::Response) -> Result<String, String> {
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    Ok(ssrf::body_text(&bytes))
}

fn method(p: &Params) -> Result<String, String> {
    match p.get("method") {
        None | Some(Value::Null) => Ok("GET".into()),
        Some(v) => js_str(v),
    }
}

async fn http_json(p: &Params, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = require_url(p, "http_json")?;
    let req = Request {
        method: method(p)?,
        headers: headers(p)?,
        body: p.get("body").map(|b| js::stringify(b).into_bytes()),
    };
    let res = fetch(&url, &req, check).await?;
    if !res.status().is_success() {
        return Err(status_error("http", &res));
    }
    let json_type = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json"));
    let text = text_of(res).await?;
    let data = if json_type {
        // ponytail: serde's parse message; Node's is V8's SyntaxError text.
        js::normalize(serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?)
    } else {
        Value::String(text)
    };
    Ok(match p.get("jsonpath").filter(|v| js::truthy(v)) {
        Some(Value::String(path)) => crate::source::apply_json_path(&data, path)
            .cloned()
            .unwrap_or(Value::Null),
        Some(_) => return Err("path.split is not a function".into()),
        None => data,
    })
}

async fn http_text(p: &Params, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = require_url(p, "http_text")?;
    let req = Request {
        method: method(p)?,
        headers: headers(p)?,
        body: match p.get("body") {
            None | Some(Value::Null) => None,
            Some(b) => Some(js_str(b)?.into_bytes()),
        },
    };
    let res = fetch(&url, &req, check).await?;
    if !res.status().is_success() {
        return Err(status_error("http", &res));
    }
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get(CONTENT_TYPE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    Ok(json!({ "body": text_of(res).await?, "status": status, "contentType": content_type }))
}

async fn rss(p: &Params, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = require_url(p, "rss")?;
    let req = Request {
        method: "GET".into(),
        headers: vec![(
            "accept".into(),
            "application/rss+xml, application/xml".into(),
        )],
        body: None,
    };
    let res = fetch(&url, &req, check).await?;
    if !res.status().is_success() {
        return Err(status_error("rss", &res));
    }
    Ok(json!({ "items": crate::source::parse_rss(&text_of(res).await?) }))
}

// ── html_scrape ──────────────────────────────────────────────────────

async fn html_scrape(p: &Params, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = require_url(p, "html_scrape")?;
    if !p.get("row").is_some_and(js::truthy) {
        return Err("art_collect_html_scrape: missing `row`".into());
    }
    let Some(Value::Object(fields)) = p.get("fields") else {
        return Err("art_collect_html_scrape: `fields` must be an object".into());
    };
    let limit = limit(p.get("limit"));
    let mut hs = headers(p)?;
    if !hs.iter().any(|(k, v)| k == "accept" && !v.is_empty()) {
        hs.retain(|(k, _)| k != "accept");
        hs.push(("accept".into(), "text/html, application/xhtml+xml".into()));
    }
    let req = Request {
        method: "GET".into(),
        headers: hs,
        body: None,
    };
    let res = fetch(&url, &req, check).await?;
    if !res.status().is_success() {
        return Err(status_error("html_scrape", &res));
    }
    let html = text_of(res).await?;
    let row = parse_selector(&js_str(&p["row"])?)?;
    let fields = fields
        .iter()
        .map(|(name, sel)| Ok((name.clone(), parse_selector(&js_str(sel)?)?)))
        .collect::<Result<Vec<_>, String>>()?;
    Ok(scrape(&html, &row, &fields, limit))
}

/// `Math.max(1, Math.min(500, params.limit ?? 100))`; `NaN` is no limit.
fn limit(v: Option<&Value>) -> f64 {
    let n = match v {
        None | Some(Value::Null) => 100.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(_) => f64::NAN,
    };
    if n.is_nan() { n } else { n.clamp(1.0, 500.0) }
}

/// The rows the selectors find in `html`: `{ items, count }`.
fn scrape(html: &str, row: &Sel, fields: &[(String, Sel)], limit: f64) -> Value {
    let mut items = vec![];
    for block in find_elements(html, row) {
        let mut item = Map::new();
        for (name, sel) in fields {
            let value = match find_elements(&block.outer, sel).into_iter().next() {
                None => String::new(),
                Some(first) => match &sel.extract_attr {
                    Some(a) => first
                        .attrs
                        .iter()
                        .find(|(k, _)| k == a)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default(),
                    None => js::trim(&decode(&strip_tags(&first.inner))).to_owned(),
                },
            };
            item.insert(name.clone(), Value::String(value));
        }
        items.push(Value::Object(item));
        #[allow(clippy::cast_precision_loss)] // a count of rows
        if items.len() as f64 >= limit {
            break;
        }
    }
    let count = items.len();
    json!({ "items": items, "count": count })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Sel {
    tag: String,
    classes: Vec<String>,
    id: Option<String>,
    attrs: Vec<(String, Option<String>)>,
    extract_attr: Option<String>,
}

static ATTR_EXTRACT: LazyLock<regress::Regex> =
    LazyLock::new(|| crate::js_regex(r"@([\w:-]+)$", false));
static TAG: LazyLock<regress::Regex> =
    LazyLock::new(|| crate::js_regex(r"^([a-zA-Z][\w-]*)", false));
static CLASS: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"^\.([\w-]+)", false));
static ID: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"^#([\w-]+)", false));
static ATTR_FILTER: LazyLock<regress::Regex> = LazyLock::new(|| {
    crate::js_regex(
        r#"^\[([\w:-]+)(?:=("([^"]*)"|'([^']*)'|([^\]]+)))?\]"#,
        false,
    )
});
static ATTRS: LazyLock<regress::Regex> = LazyLock::new(|| {
    crate::js_regex(
        r#"([\w:-]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?"#,
        false,
    )
});
static WS: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"\s+", false));
static TAGS: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"<[^>]+>", false));
static DEC: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"&#(\d+);", false));
static HEX: LazyLock<regress::Regex> =
    LazyLock::new(|| crate::js_regex(r"&#x([0-9a-fA-F]+);", false));
static NAMED: LazyLock<regress::Regex> = LazyLock::new(|| crate::js_regex(r"&([a-zA-Z]+);", false));

fn g<'a>(m: &regress::Match, s: &'a str, i: usize) -> Option<&'a str> {
    m.group(i).map(|r| &s[r])
}

/// `parseSelector`: `tag(.class|#id|[attr(=value)])*(@attr)?`.
fn parse_selector(raw: &str) -> Result<Sel, String> {
    let trimmed = js::trim(raw);
    if trimmed.is_empty() {
        return Err("html_scrape: empty selector".into());
    }
    let mut body = trimmed;
    let mut extract_attr = None;
    if let Some(m) = ATTR_EXTRACT.find(body) {
        extract_attr = g(&m, body, 1).map(str::to_owned);
        body = &body[..m.start()];
    }
    let Some(tag) = TAG.find(body).and_then(|m| g(&m, body, 1)) else {
        return Err(format!("html_scrape: selector missing tag in \"{raw}\""));
    };
    let mut sel = Sel {
        tag: tag.to_ascii_lowercase(),
        classes: vec![],
        id: None,
        attrs: vec![],
        extract_attr,
    };
    let mut rest = &body[tag.len()..];
    while !rest.is_empty() {
        let (re, what): (&regress::Regex, &str) = match rest.as_bytes()[0] {
            b'.' => (&CLASS, "class"),
            b'#' => (&ID, "id"),
            b'[' => (&ATTR_FILTER, "attribute filter"),
            _ => {
                return Err(format!(
                    "html_scrape: unsupported selector token at \"{rest}\" in \"{raw}\""
                ));
            }
        };
        let Some(m) = re.find(rest) else {
            return Err(format!("html_scrape: bad {what} in \"{raw}\""));
        };
        let name = g(&m, rest, 1).unwrap_or_default().to_owned();
        match what {
            "class" => sel.classes.push(name),
            "id" => sel.id = Some(name),
            _ => {
                let value = g(&m, rest, 3)
                    .or_else(|| g(&m, rest, 4))
                    .or_else(|| g(&m, rest, 5));
                sel.attrs.push((name, value.map(str::to_owned)));
            }
        }
        rest = &rest[m.end()..];
    }
    Ok(sel)
}

struct Element {
    outer: String,
    inner: String,
    /// Lower-cased names in first-seen order; a repeated name's last value.
    attrs: Vec<(String, String)>,
}

/// A tag as a `/i` pattern: ASCII-only folding, as JavaScript's `/i`
/// without `u` folds these letters (`[\w-]` only, nothing to escape).
fn tag_pattern(tag: &str) -> String {
    tag.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// `findElements`.
fn find_elements(html: &str, sel: &Sel) -> Vec<Element> {
    let tag = tag_pattern(&sel.tag);
    let (Ok(open), Ok(open_any), Ok(close)) = (
        regress::Regex::new(&format!(r"<{tag}\b([^>]*)>")),
        regress::Regex::new(&format!(r"<{tag}\b")),
        regress::Regex::new(&format!(r"</{tag}\s*>")),
    ) else {
        return vec![];
    };
    let mut out = vec![];
    for m in open.find_iter(html) {
        let attrs = parse_attrs(g(&m, html, 1).unwrap_or(""));
        if !matches_attrs(&attrs, sel) {
            continue;
        }
        let Some(end) = find_close_tag(html, &open_any, &close, m.end()) else {
            continue;
        };
        let close_len = format!("</{}>", sel.tag).len();
        out.push(Element {
            outer: html
                .get(m.start()..end + close_len)
                .unwrap_or(&html[m.start()..])
                .to_owned(),
            inner: html[m.end()..end].to_owned(),
            attrs,
        });
    }
    out
}

fn parse_attrs(raw: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for m in ATTRS.find_iter(raw) {
        let key = g(&m, raw, 1).unwrap_or_default().to_ascii_lowercase();
        let value = g(&m, raw, 2)
            .or_else(|| g(&m, raw, 3))
            .or_else(|| g(&m, raw, 4))
            .unwrap_or("")
            .to_owned();
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

fn matches_attrs(attrs: &[(String, String)], sel: &Sel) -> bool {
    let get = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if let Some(id) = &sel.id
        && get("id") != Some(id.as_str())
    {
        return false;
    }
    if !sel.classes.is_empty() {
        let class = get("class").unwrap_or("");
        let tokens: Vec<&str> = split_ws(class);
        if !sel.classes.iter().all(|c| tokens.contains(&c.as_str())) {
            return false;
        }
    }
    sel.attrs.iter().all(|(name, value)| match get(name) {
        None => false,
        Some(v) => value.as_deref().is_none_or(|want| want == v),
    })
}

fn split_ws(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut last = 0;
    for m in WS.find_iter(s) {
        out.push(&s[last..m.start()]);
        last = m.end();
    }
    out.push(&s[last..]);
    out.retain(|t| !t.is_empty());
    out
}

/// A cursor over the matches of one pattern.
struct Exec<'r> {
    re: &'r regress::Regex,
    last: usize,
}

impl Exec<'_> {
    /// The next match at or after the cursor, which moves past it. Once a
    /// search fails, every later one does.
    fn exec(&mut self, s: &str) -> Option<(usize, usize)> {
        let found = (self.last <= s.len())
            .then(|| self.re.find_from(s, self.last).next())
            .flatten()
            .map(|m| (m.start(), m.end()));
        self.last = found.map_or(usize::MAX, |(_, end)| end);
        found
    }
}

/// `findCloseTag`: the index of the `</tag>` closing the element opened
/// before `from`, nested same-name elements counted.
///
/// Deviation (known-issue candidate, docs/handoffs/5d1366fd.md): Node's
/// global `RegExp`s reset `lastIndex` to 0 after a failed search, so its
/// loop rescans from the document start and never ends once an element
/// nests another of its tag (the refresh hangs). Here a failed search stays
/// failed and the nesting is counted once.
fn find_close_tag(
    html: &str,
    open: &regress::Regex,
    close: &regress::Regex,
    from: usize,
) -> Option<usize> {
    let (mut o, mut c) = (
        Exec {
            re: open,
            last: from,
        },
        Exec {
            re: close,
            last: from,
        },
    );
    let mut depth = 1u32;
    loop {
        let om = o.exec(html);
        let cm = c.exec(html);
        let is_open = match (om, cm) {
            (None, None) => return None,
            (None, Some(_)) => false,
            (Some(_), None) => true,
            (Some((os, _)), Some((cs, _))) if os < cs => {
                c.last = cs;
                true
            }
            (Some((os, _)), Some(_)) => {
                o.last = os;
                false
            }
        };
        if is_open {
            depth += 1;
        } else {
            depth -= 1;
            if depth == 0 {
                return cm.map(|(cs, _)| cs);
            }
        }
    }
}

fn strip_tags(html: &str) -> String {
    let spaced = crate::render::replace_all(&TAGS, html, |_, _| " ".into());
    crate::render::replace_all(&WS, &spaced, |_, _| " ".into())
}

/// `String.fromCharCode(n)`: the code unit `ToUint16(n)`.
// ponytail: a lone surrogate becomes U+FFFD (a Rust string cannot hold it).
fn from_char_code(n: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0..65536
    let unit = if n.is_finite() {
        n.trunc().rem_euclid(65536.0) as u16
    } else {
        0
    };
    String::from_utf16_lossy(&[unit])
}

fn decode(s: &str) -> String {
    use crate::render::replace_all;
    let s = replace_all(&DEC, s, |_, g| {
        from_char_code(js::string_to_number(g[0].unwrap_or("")).unwrap_or(f64::NAN))
    });
    let s = replace_all(&HEX, &s, |_, g| {
        let n = g[0].unwrap_or("").chars().fold(0.0, |acc, c| {
            acc * 16.0 + f64::from(c.to_digit(16).unwrap_or(0))
        });
        from_char_code(n)
    });
    replace_all(&NAMED, &s, |m, g| {
        match g[0].unwrap_or("") {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => " ",
            _ => m,
        }
        .to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(s: &str) -> Sel {
        parse_selector(s).unwrap()
    }

    #[test]
    fn selectors_parse_like_node() {
        assert_eq!(
            sel(" A.story.top#main[data-x][rel=\"next\"]@href "),
            Sel {
                tag: "a".into(),
                classes: vec!["story".into(), "top".into()],
                id: Some("main".into()),
                attrs: vec![("data-x".into(), None), ("rel".into(), Some("next".into()))],
                extract_attr: Some("href".into()),
            }
        );
        assert_eq!(
            parse_selector(" ").unwrap_err(),
            "html_scrape: empty selector"
        );
        assert_eq!(
            parse_selector(".x").unwrap_err(),
            "html_scrape: selector missing tag in \".x\""
        );
        assert_eq!(
            parse_selector("a>b").unwrap_err(),
            "html_scrape: unsupported selector token at \">b\" in \"a>b\""
        );
        assert_eq!(
            parse_selector("a.").unwrap_err(),
            "html_scrape: bad class in \"a.\""
        );
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact small integers and NaN
    fn scrapes_nested_rows_and_fields() {
        let html = r#"<ul><li class="item"><a href="/1">One &amp; <b>only</b></a><DIV>x<div>y</div></DIV></li>
<li class="item other"><a href='/2'>Two&#33;&#x21;&nbsp;</a></li><li class="skip"><a href="/3">3</a></li></ul>"#;
        let fields = vec![
            ("title".to_owned(), sel("a")),
            ("url".to_owned(), sel("a@href")),
            ("box".to_owned(), sel("div")),
            ("none".to_owned(), sel("span")),
        ];
        let out = scrape(html, &sel("li.item"), &fields, 100.0);
        assert_eq!(
            out,
            json!({"items": [
                {"title": "One & only", "url": "/1", "box": "x y", "none": ""},
                {"title": "Two!!", "url": "/2", "box": "", "none": ""}
            ], "count": 2})
        );
        assert_eq!(scrape(html, &sel("li.item"), &fields, 1.0)["count"], 1);
        assert_eq!(limit(Some(&json!("0"))), 1.0);
        assert!(limit(Some(&json!({}))).is_nan());
    }

    #[tokio::test]
    async fn dispatch_checks_registry_and_params() {
        let pass: &HopCheck<'_> = &|_, _| Ok(());
        let run = |id: &'static str, p: Value| async move { dispatch(id, &p, pass).await };
        assert_eq!(
            run("art_collect_nope", json!({})).await.unwrap_err(),
            "toolbox: collector \"art_collect_nope\" is not registered"
        );
        assert_eq!(
            run("art_widget_table", json!({})).await.unwrap_err(),
            "toolbox: \"art_widget_table\" is a widget tool, not a collector"
        );
        assert_eq!(
            run("art_collect_rss", json!({})).await.unwrap_err(),
            "art_collect_rss: missing `url`"
        );
        assert_eq!(
            run("art_collect_mcp", json!({"server": "s"}))
                .await
                .unwrap_err(),
            "art_collect_mcp: missing `server` or `tool`"
        );
        assert_eq!(
            run("art_collect_octipus_tool", json!({"tool": "x__y"}))
                .await
                .unwrap(),
            Collected::NeedsAgentRuntime
        );
        assert!(needs_agent_runtime(
            "art_collect_mcp",
            &json!({"server": "s", "tool": "t"})
        ));
        let blocked = run(
            "art_collect_http_json",
            json!({"url": "http://127.0.0.1:1/x"}),
        )
        .await
        .unwrap_err();
        assert!(
            blocked.starts_with("URL blocked (SSRF guard): "),
            "{blocked}"
        );
        let denied: &HopCheck<'_> = &|u, _| Err(format!("denied {u}"));
        assert_eq!(
            dispatch("art_collect_rss", &json!({"url": "https://e.x/f"}), denied)
                .await
                .unwrap_err(),
            "denied https://e.x/f"
        );
        assert_eq!(
            run(
                "art_collect_http_text",
                json!({"url": "https://e.x", "headers": {"a": "{{secret:k}}"}})
            )
            .await
            .unwrap_err(),
            crate::repository::CREDENTIAL_REFUSAL
        );
    }
}
