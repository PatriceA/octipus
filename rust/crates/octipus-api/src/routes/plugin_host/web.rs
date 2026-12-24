//! `web:read` of src/api/routes/plugin-host.ts: one public page fetched
//! through the SSRF guard (src/core/web-read/fetch.ts), judged by the egress
//! policy as `plugin:<name>`, turned into a clean article
//! (src/core/web-read/extract.ts with the reader serializer of
//! src/core/html/sanitize.ts), then capped.
//!
//! The parser is html5ever (a spec HTML5 tree builder), where Node uses
//! htmlparser2 (a lenient tokenizer that only nests what it sees). The trees
//! differ on markup a browser would repair: html5ever adds the implied
//! `html`/`head`/`body` and `tbody`, re-parents misnested formatting tags
//! (adoption agency), moves stray table text out of the table (foster
//! parenting) and keeps `<template>` children in a separate fragment. The
//! extractor reads elements by name only, so well-formed pages come out the
//! same; repaired ones can score or serialize slightly differently.
//!
//! Every walk is iterative: a hostile page nested a hundred thousand deep
//! must not overflow the stack.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use html5ever::interface::{Attribute, ElementFlags, NodeOrText, QualName, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use octipus_models::js;
use octipus_models::ssrf;
use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge, hop_refusal};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

use crate::AppState;

use super::authz::{Host, Out, run};
use super::tasks::{body_of, invalid};
use super::validate as v;

const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// `MAX_HTML_BYTES`.
const MAX_HTML_BYTES: usize = 5_000_000;
/// `WEB_READ_MAX_CHARS` (UTF-16 units).
const WEB_READ_MAX_CHARS: usize = 100_000;
/// `WEB_READ_MAX_HTML` (UTF-16 units).
const WEB_READ_MAX_HTML: usize = 400_000;

// ─── sanitize.ts (reader mode) ──────────────────────────────────────────────

/// `STRIP_TAGS`.
const STRIP_TAGS: [&str; 24] = [
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "iframe", "svg",
    "math", "button", "input", "select", "textarea", "template", "object", "embed", "video",
    "audio", "source", "track", "param", "picture",
];

/// `ALLOWED_TAGS`.
const ALLOWED_TAGS: [&str; 29] = [
    "p",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "li",
    "blockquote",
    "pre",
    "code",
    "em",
    "strong",
    "b",
    "i",
    "a",
    "img",
    "figure",
    "figcaption",
    "table",
    "thead",
    "tbody",
    "tr",
    "td",
    "th",
    "br",
    "hr",
];

fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    escape_text(s).replace('"', "&quot;")
}

/// `isPrivateHostLiteral`.
fn is_private_host_literal(host: &str) -> bool {
    let h = host.strip_prefix('[').unwrap_or(host);
    let h = h.strip_suffix(']').unwrap_or(h).to_lowercase();
    if h == "localhost" {
        return true;
    }
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let n = |i: usize| parts[i].parse::<u32>().unwrap_or(999);
        let (a, b) = (n(0), n(1));
        if a == 0 || a == 10 || a == 127 {
            return true;
        }
        if (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 169 && b == 254)
            || (a == 100 && (64..=127).contains(&b))
        {
            return true;
        }
    }
    let ula = h.len() > 4
        && h.as_bytes()[0] == b'f'
        && matches!(h.as_bytes()[1], b'c' | b'd')
        && h.as_bytes()[2].is_ascii_hexdigit()
        && h.as_bytes()[3].is_ascii_hexdigit()
        && h.as_bytes()[4] == b':';
    h == "::1" || h.starts_with("fe80:") || ula
}

/// `safeUrl`: http(s) or relative, no private-IP host; the original (trimmed) string.
fn safe_url(raw: Option<&str>) -> Option<String> {
    let v = js::trim(raw?);
    if v.is_empty() {
        return None;
    }
    let base = url::Url::parse("https://sanitize.invalid/").ok()?;
    let u = url::Url::options().base_url(Some(&base)).parse(v).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    if is_private_host_literal(u.host_str().unwrap_or_default()) {
        return None;
    }
    Some(v.to_owned())
}

// ─── The tree ───────────────────────────────────────────────────────────────

fn tag(h: &Handle) -> Option<&str> {
    match &h.data {
        NodeData::Element { name, .. } => Some(&*name.local),
        _ => None,
    }
}

/// The first attribute of that name (htmlparser2 keeps the first, as html5ever does).
fn attr(h: &Handle, key: &str) -> Option<String> {
    match &h.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .find(|a| &*a.name.local == key)
            .map(|a| a.value.to_string()),
        _ => None,
    }
}

/// `getElementsByTagName('*', root, true)`: the elements under `root`, in document order.
fn elements(root: &Handle) -> Vec<Handle> {
    let mut out = vec![];
    let mut stack: Vec<Handle> = root.children.borrow().iter().rev().cloned().collect();
    while let Some(n) = stack.pop() {
        stack.extend(n.children.borrow().iter().rev().cloned());
        if tag(&n).is_some() {
            out.push(n);
        }
    }
    out
}

fn by_tag(root: &Handle, name: &str) -> Vec<Handle> {
    elements(root)
        .into_iter()
        .filter(|e| tag(e).is_some_and(|t| t.eq_ignore_ascii_case(name)))
        .collect()
}

/// domutils `removeElement`.
fn detach(h: &Handle) {
    let Some(parent) = h.parent.take().and_then(|w| w.upgrade()) else {
        return;
    };
    parent.children.borrow_mut().retain(|c| !Rc::ptr_eq(c, h));
}

/// domutils `textContent`.
fn text_content(root: &Handle) -> String {
    let mut out = String::new();
    let mut stack = vec![Rc::clone(root)];
    while let Some(n) = stack.pop() {
        match &n.data {
            NodeData::Text { contents } => out.push_str(&contents.borrow()),
            NodeData::Comment { .. } => {}
            _ => stack.extend(n.children.borrow().iter().rev().cloned()),
        }
    }
    out
}

/// `serialize(node)` with the reader allowlist: allowed tags with their
/// `href`/`src`/`alt` (URLs through [`safe_url`]), every other tag unwrapped.
fn serialize(root: &Handle) -> String {
    enum Step {
        Enter(Handle),
        Close(String),
    }
    let mut out = String::new();
    let mut stack = vec![Step::Enter(Rc::clone(root))];
    while let Some(step) = stack.pop() {
        let n = match step {
            Step::Close(t) => {
                out.push_str(&t);
                continue;
            }
            Step::Enter(n) => n,
        };
        if let NodeData::Text { contents } = &n.data {
            out.push_str(&escape_text(&contents.borrow()));
            continue;
        }
        let Some(name) = tag(&n).map(str::to_ascii_lowercase) else {
            continue;
        };
        if ALLOWED_TAGS.contains(&name.as_str()) {
            let keys: &[&str] = match name.as_str() {
                "a" => &["href"],
                "img" => &["src", "alt"],
                _ => &[],
            };
            let mut attrs = String::new();
            for key in keys {
                let mut val = attr(&n, key);
                if matches!(*key, "href" | "src") {
                    val = safe_url(val.as_deref());
                }
                if let Some(val) = val.filter(|v| !v.is_empty()) {
                    let _ = write!(attrs, " {key}=\"{}\"", escape_attr(&val));
                }
            }
            let _ = write!(out, "<{name}{attrs}>");
            if matches!(name.as_str(), "br" | "hr" | "img") {
                continue;
            }
            stack.push(Step::Close(format!("</{name}>")));
        }
        stack.extend(n.children.borrow().iter().rev().cloned().map(Step::Enter));
    }
    out
}

// ─── Parsing, bounded ───────────────────────────────────────────────────────

/// Deepest element nesting parsed. html5ever's tree builder scans its stack
/// of open elements on most start tags, so a page nested N deep costs N² (a
/// 5 MB page of `<div>`s would never finish); Node's recursive `textContent`
/// fails on such a page too (a `RangeError`, answered `fetch_failed`).
// ponytail: refuses past 1024 levels where Node fails only past its stack
// (several thousand); Blink flattens past 512, so real pages stay far below.
const MAX_DEPTH: u32 = 1024;
/// Input fed between depth checks.
const CHUNK: usize = 16 * 1024;

type NodePtr = *const markup5ever_rcdom::Node;

/// [`RcDom`] that records each node's depth and notes nesting past [`MAX_DEPTH`].
#[derive(Default)]
struct Bounded {
    dom: RcDom,
    depth: std::cell::RefCell<HashMap<NodePtr, u32>>,
    deep: std::cell::Cell<bool>,
}

impl Bounded {
    fn depth_of(&self, h: &Handle) -> u32 {
        self.depth
            .borrow()
            .get(&Rc::as_ptr(h))
            .copied()
            .unwrap_or(0)
    }

    fn place(&self, child: &NodeOrText<Handle>, depth: u32) {
        if let NodeOrText::AppendNode(n) = child {
            self.depth.borrow_mut().insert(Rc::as_ptr(n), depth);
            if depth > MAX_DEPTH {
                self.deep.set(true);
            }
        }
    }
}

impl TreeSink for Bounded {
    type Handle = Handle;
    type Output = Self;
    type ElemName<'a> = <RcDom as TreeSink>::ElemName<'a>;

    fn finish(self) -> Self {
        self
    }
    fn parse_error(&self, msg: std::borrow::Cow<'static, str>) {
        self.dom.parse_error(msg);
    }
    fn get_document(&self) -> Handle {
        self.dom.get_document()
    }
    fn elem_name<'a>(&'a self, target: &'a Handle) -> Self::ElemName<'a> {
        self.dom.elem_name(target)
    }
    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Handle {
        self.dom.create_element(name, attrs, flags)
    }
    fn create_comment(&self, text: StrTendril) -> Handle {
        self.dom.create_comment(text)
    }
    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Handle {
        self.dom.create_pi(target, data)
    }
    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        self.place(&child, self.depth_of(parent) + 1);
        self.dom.append(parent, child);
    }
    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        prev: &Handle,
        child: NodeOrText<Handle>,
    ) {
        self.place(&child, self.depth_of(element).max(self.depth_of(prev) + 1));
        self.dom.append_based_on_parent_node(element, prev, child);
    }
    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        self.dom
            .append_doctype_to_document(name, public_id, system_id);
    }
    fn get_template_contents(&self, target: &Handle) -> Handle {
        let contents = self.dom.get_template_contents(target);
        let d = self.depth_of(target) + 1;
        self.depth.borrow_mut().insert(Rc::as_ptr(&contents), d);
        contents
    }
    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        self.dom.same_node(x, y)
    }
    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.dom.set_quirks_mode(mode);
    }
    fn append_before_sibling(&self, sibling: &Handle, new_node: NodeOrText<Handle>) {
        self.place(&new_node, self.depth_of(sibling));
        self.dom.append_before_sibling(sibling, new_node);
    }
    fn add_attrs_if_missing(&self, target: &Handle, attrs: Vec<Attribute>) {
        self.dom.add_attrs_if_missing(target, attrs);
    }
    fn remove_from_parent(&self, target: &Handle) {
        self.dom.remove_from_parent(target);
    }
    fn reparent_children(&self, node: &Handle, new_parent: &Handle) {
        let d = self.depth_of(new_parent) + 1;
        for c in node.children.borrow().iter() {
            self.place(&NodeOrText::AppendNode(Rc::clone(c)), d);
        }
        self.dom.reparent_children(node, new_parent);
    }
}

/// The parsed document, or `None` past [`MAX_DEPTH`].
fn parse(html: &str) -> Option<RcDom> {
    let mut parser = html5ever::parse_document(Bounded::default(), html5ever::ParseOpts::default());
    let mut rest = html;
    while !rest.is_empty() {
        let mut cut = rest.len().min(CHUNK);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        parser.process(StrTendril::from_slice(&rest[..cut]));
        rest = &rest[cut..];
        if parser.tokenizer.sink.sink.deep.get() {
            return None;
        }
    }
    let done = parser.finish();
    (!done.deep.get()).then_some(done.dom)
}

// ─── extract.ts ─────────────────────────────────────────────────────────────

fn rx(p: &str) -> Regex {
    // Static patterns: a failure is a programming error caught by the tests.
    Regex::new(p).unwrap_or_else(|e| panic!("{e}"))
}

static CHROME_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)(^|[\s_-])(nav|menu|footer|header|sidebar|comment|share|social|promo|advert|ad|cookie|banner|related|newsletter|subscribe)([\s_-]|$)",
    )
});
static WS_NEWLINE: LazyLock<Regex> = LazyLock::new(|| rx(r"\s+\n"));
static BLANKS: LazyLock<Regex> = LazyLock::new(|| rx(r"[ \t]+"));
static NEWLINES: LazyLock<Regex> = LazyLock::new(|| rx(r"\n{3,}"));

/// `WebArticle`.
#[derive(Debug)]
struct Article {
    title: String,
    byline: Option<String>,
    site_name: Option<String>,
    published_at: Option<String>,
    lead_image: Option<String>,
    content_html: String,
    text_content: String,
    word_count: usize,
}

/// `metaContent`.
fn meta_content(metas: &[Handle], key: &str, values: &[&str]) -> Option<String> {
    metas.iter().find_map(|m| {
        let k = attr(m, key).unwrap_or_default().to_lowercase();
        if !values.contains(&k.as_str()) {
            return None;
        }
        let c = attr(m, "content")?;
        let t = js::trim(&c);
        (!t.is_empty()).then(|| t.to_owned())
    })
}

/// What `scoreNode` needs of a subtree's text, composable from its
/// children: the length (UTF-16 units) once whitespace runs collapse to one
/// space and the ends are trimmed, and whether it starts/ends with space.
/// One bottom-up pass scores every candidate (Node re-reads each subtree,
/// quadratic on deep pages).
#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // the composable facts of one text run
struct Span {
    core: usize,
    lead: bool,
    trail: bool,
    content: bool,
    space: bool,
}

impl Span {
    fn of_text(s: &str) -> Self {
        let mut out = Self::default();
        let mut pending = false;
        for c in s.chars() {
            if js::js_space(c) {
                out.space = true;
                if out.content {
                    pending = true;
                } else {
                    out.lead = true;
                }
            } else {
                if pending {
                    out.core += 1;
                    pending = false;
                }
                out.content = true;
                out.core += c.len_utf16();
            }
        }
        out.trail = pending || (!out.content && out.space);
        out
    }

    fn join(self, b: Self) -> Self {
        match (self.content, b.content) {
            (false, _) => Self {
                lead: self.space || b.lead,
                trail: b.trail || (!b.content && self.space),
                space: self.space || b.space,
                ..b
            },
            (true, false) => Self {
                trail: self.trail || b.space,
                space: true,
                ..self
            },
            (true, true) => Self {
                core: self.core + b.core + usize::from(self.trail || b.lead),
                lead: self.lead,
                trail: b.trail,
                content: true,
                space: self.space || b.space,
            },
        }
    }
}

/// Every node's `scoreNode` (visible text length, spaces collapsed), by address.
fn scores(root: &Handle) -> HashMap<*const markup5ever_rcdom::Node, usize> {
    let mut spans: HashMap<*const markup5ever_rcdom::Node, Span> = HashMap::new();
    let mut stack = vec![(Rc::clone(root), false)];
    while let Some((n, done)) = stack.pop() {
        if !done {
            stack.push((Rc::clone(&n), true));
            stack.extend(n.children.borrow().iter().map(|c| (Rc::clone(c), false)));
            continue;
        }
        let span = match &n.data {
            NodeData::Text { contents } => Span::of_text(&contents.borrow()),
            NodeData::Comment { .. } => Span::default(),
            _ => n
                .children
                .borrow()
                .iter()
                .map(|c| spans.get(&Rc::as_ptr(c)).copied().unwrap_or_default())
                .fold(Span::default(), Span::join),
        };
        spans.insert(Rc::as_ptr(&n), span);
    }
    spans.into_iter().map(|(k, v)| (k, v.core)).collect()
}

/// The highest scorer, the first one on a tie (`sort` is stable).
fn best(
    candidates: Vec<Handle>,
    scored: &HashMap<*const markup5ever_rcdom::Node, usize>,
) -> Option<(Handle, usize)> {
    candidates
        .into_iter()
        .map(|c| {
            let s = scored.get(&Rc::as_ptr(&c)).copied().unwrap_or_default();
            (c, s)
        })
        .fold(None, |acc, (c, s)| match acc {
            Some((_, top)) if top >= s => acc,
            _ => Some((c, s)),
        })
}

/// `extractArticle`. `url` stands in for a missing title. `None`: nested
/// past [`MAX_DEPTH`].
#[allow(clippy::too_many_lines)] // extractArticle, one Node function
fn extract_article(html: &str, url: &str) -> Option<Article> {
    let dom = parse(html)?;
    let doc = &dom.document;
    let metas = by_tag(doc, "meta");
    let first_text = |name: &str| {
        by_tag(doc, name)
            .first()
            .map(|e| js::trim(&text_content(e)).to_owned())
            .unwrap_or_default()
    };
    let title = [
        meta_content(&metas, "property", &["og:title"]),
        meta_content(&metas, "name", &["twitter:title"]),
    ]
    .into_iter()
    .flatten()
    .next()
    .or_else(|| Some(first_text("title")).filter(|t| !t.is_empty()))
    .or_else(|| Some(first_text("h1")).filter(|t| !t.is_empty()))
    .unwrap_or_else(|| url.to_owned());
    let byline = meta_content(&metas, "name", &["author"])
        .or_else(|| meta_content(&metas, "property", &["article:author"]));
    let site_name = meta_content(&metas, "property", &["og:site_name"]);
    let published_at = meta_content(&metas, "property", &["article:published_time"])
        .or_else(|| meta_content(&metas, "name", &["date", "pubdate", "publishdate"]));
    let lead_image = safe_url(
        meta_content(&metas, "property", &["og:image"])
            .or_else(|| meta_content(&metas, "name", &["twitter:image"]))
            .as_deref(),
    );

    for t in STRIP_TAGS {
        for el in by_tag(doc, t) {
            detach(&el);
        }
    }

    let scored = scores(doc);
    let all = elements(doc);
    let semantic: Vec<Handle> = by_tag(doc, "article")
        .into_iter()
        .chain(by_tag(doc, "main"))
        .chain(
            all.iter()
                .filter(|e| attr(e, "role").as_deref() == Some("main"))
                .cloned(),
        )
        .collect();
    let mut main = best(semantic, &scored);
    if main.as_ref().is_none_or(|(_, s)| *s < 200) {
        let candidates = by_tag(doc, "section")
            .into_iter()
            .chain(by_tag(doc, "div"))
            .collect();
        if let Some((b, s)) = best(candidates, &scored)
            && s > main.as_ref().map_or(0, |(_, m)| *m)
        {
            main = Some((b, s));
        }
    }
    let main = main
        .map(|(m, _)| m)
        .or_else(|| by_tag(doc, "body").into_iter().next());

    let Some(main) = main else {
        return Some(Article {
            title: Some(js::trim(&title).to_owned())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| url.to_owned()),
            byline,
            site_name,
            published_at,
            lead_image,
            content_html: String::new(),
            text_content: String::new(),
            word_count: 0,
        });
    };
    // `pruneChrome`.
    for el in elements(&main) {
        let sig = format!(
            "{} {}",
            attr(&el, "class").unwrap_or_default(),
            attr(&el, "id").unwrap_or_default()
        );
        if !js::trim(&sig).is_empty() && CHROME_RE.is_match(&sig) {
            detach(&el);
        }
    }
    let content_html = js::trim(&WS_NEWLINE.replace_all(&serialize(&main), "\n")).to_owned();
    let text = text_content(&main);
    let text = BLANKS.replace_all(&text, " ");
    let text = js::trim(&NEWLINES.replace_all(&text, "\n\n")).to_owned();
    let word_count = text.split(js::js_space).filter(|w| !w.is_empty()).count();
    Some(Article {
        title: Some(js::trim(&title).to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| url.to_owned()),
        byline,
        site_name,
        published_at,
        lead_image,
        content_html,
        text_content: text,
        word_count,
    })
}

/// The first `n` UTF-16 units of `s` (`slice(0, n)`).
fn utf16_prefix(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n).min(s.len())]
}

/// The handler's answer: the article, capped (`truncated`).
fn answer(a: Article, url: &str) -> Value {
    let text_len = js::utf16_len(&a.text_content);
    let html_len = js::utf16_len(&a.content_html);
    let truncated = text_len > WEB_READ_MAX_CHARS || html_len > WEB_READ_MAX_HTML;
    let mut o = Map::new();
    o.insert("url".into(), json!(url));
    o.insert("title".into(), json!(a.title));
    for (k, v) in [
        ("byline", a.byline),
        ("siteName", a.site_name),
        ("publishedAt", a.published_at),
        ("leadImage", a.lead_image),
    ] {
        if let Some(v) = v {
            o.insert(k.into(), json!(v));
        }
    }
    let html = if html_len > WEB_READ_MAX_HTML {
        ""
    } else {
        a.content_html.as_str()
    };
    o.insert("contentHtml".into(), json!(html));
    o.insert(
        "textContent".into(),
        json!(utf16_prefix(&a.text_content, WEB_READ_MAX_CHARS)),
    );
    o.insert("wordCount".into(), json!(a.word_count));
    o.insert(
        "estReadMinutes".into(),
        json!(a.word_count.div_ceil(200).max(1)),
    );
    o.insert("truncated".into(), json!(truncated));
    Value::Object(o)
}

// ─── fetch.ts ───────────────────────────────────────────────────────────────

/// `WebReadError`: the message (logged only) and whether a guard refused it.
#[derive(Debug)]
struct WebReadError {
    message: String,
    blocked: bool,
}

impl WebReadError {
    fn failed(message: String) -> Self {
        Self {
            message,
            blocked: false,
        }
    }
}

/// `readCapped`: at most [`MAX_HTML_BYTES`] of the body, decoded as UTF-8.
async fn read_capped(mut res: reqwest::Response) -> Result<String, String> {
    let mut all: Vec<u8> = vec![];
    while all.len() < MAX_HTML_BYTES {
        match res.chunk().await.map_err(|e| e.without_url().to_string())? {
            Some(c) => {
                let room = MAX_HTML_BYTES - all.len();
                all.extend_from_slice(&c[..c.len().min(room)]);
            }
            None => break,
        }
    }
    Ok(ssrf::body_text(&all))
}

/// `fetchArticle` under `withEgressSubject({ tool: plugin:<name>, userId })`.
async fn fetch_article(
    url: &str,
    judge: Option<&PolicyJudge>,
    user_id: &str,
    tool: &str,
) -> Result<Article, WebReadError> {
    let req = ssrf::Request {
        method: "GET".into(),
        headers: vec![
            ("User-Agent".into(), BROWSER_UA.into()),
            (
                "Accept".into(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
            ),
        ],
        body: None,
    };
    let ctx = octipus_tools::ToolContext {
        user_id: user_id.to_owned(),
        ..Default::default()
    };
    let egress_refused = AtomicBool::new(false);
    let check = |hop: &str, resolved: Option<&[std::net::IpAddr]>| {
        let Some(judge) = judge else {
            return Ok(());
        };
        hop_refusal(judge, &ctx, tool, hop, resolved).inspect_err(|_| {
            egress_refused.store(true, Ordering::Relaxed);
        })
    };
    let work = async {
        let res = ssrf::fetch_guarded_response_with(
            url,
            &req,
            5,
            &ssrf::system_resolve,
            ssrf::is_private_ip,
            &check,
        )
        .await
        .map_err(|message| {
            let lower = message.to_lowercase();
            WebReadError {
                blocked: egress_refused.load(Ordering::Relaxed)
                    || lower.contains("ssrf guard")
                    || lower.contains("blocked"),
                message,
            }
        })?;
        let status = res.status().as_u16();
        if !res.status().is_success() {
            return Err(WebReadError::failed(format!(
                "Web read failed: HTTP {status} for {url}"
            )));
        }
        let header = |k: &str| {
            res.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        let content_type = header("content-type");
        let lower = content_type.to_lowercase();
        if !content_type.is_empty() && !lower.contains("html") && !lower.contains("xml") {
            return Err(WebReadError::failed(format!(
                "Only HTML pages can be read pages (got \"{content_type}\")"
            )));
        }
        let declared = js::string_to_number(&header("content-length")).unwrap_or(0.0);
        #[allow(clippy::cast_precision_loss)]
        if declared > MAX_HTML_BYTES as f64 {
            return Err(WebReadError::failed(format!(
                "Page too large ({} MB)",
                js::number_to_string((declared / 1e6).round())
            )));
        }
        read_capped(res).await.map_err(WebReadError::failed)
    };
    let html = tokio::time::timeout(Duration::from_secs(15), work)
        .await
        .map_err(|_| WebReadError::failed("The operation was aborted due to timeout".into()))??;
    // Off the async workers: a large page parses for a while.
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || extract_article(&html, &url))
        .await
        .map_err(|e| WebReadError::failed(e.to_string()))?
        .ok_or_else(|| WebReadError::failed("Maximum call stack size exceeded".into()))
}

/// `webReadAuditOf`: the host and a sha256 of the whole URL, never the URL.
fn audit_of(url: &str) -> (String, String) {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| {
            let h = u.host_str()?.to_owned();
            Some(u.port().map_or_else(|| h.clone(), |p| format!("{h}:{p}")))
        })
        .unwrap_or_default();
    (host, super::super::plugin_host::sha256_hex(url))
}

/// The install's `security.egressPolicy`, judged as `subject` on the
/// `fetch` path; `None` when the policy changes nothing.
async fn judge_of(
    state: &AppState,
    subject: &str,
    db: sqlx::PgPool,
) -> Result<Option<PolicyJudge>, ()> {
    let raw = match state.native.as_ref() {
        Some(n) => n
            .settings()
            .current()
            .await
            .and_then(|s| s.service.get("security.egressPolicy").cloned()),
        None => None,
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_value::<EgressPolicy>(raw.clone()) {
        Ok(p) => Ok(PolicyJudge::active(
            p,
            subject.to_owned(),
            "fetch",
            Some(db),
        )),
        // ponytail: an active policy this front cannot read refuses the fetch
        // (fail closed); Node validates the setting on write, so it never parses badly there.
        Err(_) if crate::routes::settings_host::egress_policy_active(&raw) => Err(()),
        Err(_) => Ok(None),
    }
}

/// The hash of a page's article text, for a schedule that watches it: the
/// same guarded read as `web:read`, without a plugin.
pub(crate) async fn watched_page(
    state: &AppState,
    db: &sqlx::PgPool,
    user_id: &str,
    url: &str,
) -> Result<Value, String> {
    let judge = judge_of(state, "schedule", db.clone())
        .await
        .map_err(|()| "security.egressPolicy does not parse")?;
    let page = fetch_article(url, judge.as_ref(), user_id, "schedule")
        .await
        .map_err(|e| e.message)?;
    let text = format!("{}\n{}", page.title, page.text_content);
    Ok(super::sha256_hex(&text).into())
}

/// `POST /plugin-host/web/read`.
#[allow(clippy::too_many_lines)] // one Node handler, its refusals included
pub(crate) async fn web_read(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::web_read) else {
        return invalid();
    };
    let url = b
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let host = Host {
        state: Arc::clone(&h.state),
        headers: h.headers.clone(),
        ip: h.ip.clone(),
    };
    run(&h, "web.read", Some("web:read"), false, |a| async move {
        let (url_host, sha) = audit_of(&url);
        let mut details = Map::new();
        details.insert("host".into(), json!(url_host));
        details.insert("urlSha256".into(), json!(sha));
        let plugin = a.grant.plugin.clone();
        let fetched = match judge_of(&host.state, &format!("plugin:{plugin}"), a.db.clone()).await {
            Ok(judge) => {
                fetch_article(
                    &url,
                    judge.as_ref(),
                    &a.grant.user_id,
                    &format!("plugin:{plugin}"),
                )
                .await
            }
            Err(()) => Err(WebReadError {
                message: "security.egressPolicy does not parse".into(),
                blocked: true,
            }),
        };
        let mut out = match fetched {
            Ok(article) => Out::ok(answer(article, &url)),
            Err(err) => {
                let code = if err.blocked {
                    "blocked"
                } else {
                    "fetch_failed"
                };
                tracing::info!(
                    err = err.message,
                    plugin,
                    host = url_host,
                    code,
                    "plugin-host: web:read refused or failed"
                );
                let error = if err.blocked {
                    "This address may not be fetched"
                } else {
                    "The page could not be fetched"
                };
                details.insert("code".into(), json!(code));
                Out {
                    status: Some(StatusCode::UNPROCESSABLE_ENTITY),
                    body: json!({ "error": error, "code": code }),
                    ..Out::default()
                }
            }
        };
        out.details = details;
        Ok(out)
    })
    .await
}

#[cfg(test)]
mod unit {
    use super::*;

    /// src/core/web-read/extract.test.ts `ARTICLE`.
    const ARTICLE: &str = r#"<!doctype html><html><head>
  <title>Site — My Article</title>
  <meta property="og:title" content="My Article">
  <meta property="og:site_name" content="Example News">
  <meta name="author" content="Jane Doe">
  <meta property="article:published_time" content="2026-05-01T10:00:00Z">
  <meta property="og:image" content="https://cdn.example.com/lead.jpg">
</head><body>
  <nav class="site-nav"><a href="/">Home</a><a href="/about">About</a></nav>
  <header>banner junk</header>
  <article>
    <h1>My Article</h1>
    <p>This is the <strong>first</strong> paragraph with real content worth reading.</p>
    <p>A second paragraph that adds more words so the article scores well above chrome.</p>
    <aside class="related">Related links you should ignore</aside>
    <script>window.tracker = function(){ steal() }</script>
    <p>Final paragraph. <a href="https://example.com/more">Read more</a> and <a href="javascript:alert(1)">bad</a>.</p>
  </article>
  <footer>copyright</footer>
  <div class="advert">BUY NOW</div>
</body></html>"#;

    #[test]
    fn extracts_metadata_prose_and_sanitizes() {
        let d = extract_article(ARTICLE, "https://example.com/post").unwrap();
        assert_eq!(d.title, "My Article");
        assert_eq!(d.byline.as_deref(), Some("Jane Doe"));
        assert_eq!(d.site_name.as_deref(), Some("Example News"));
        assert_eq!(d.published_at.as_deref(), Some("2026-05-01T10:00:00Z"));
        assert_eq!(
            d.lead_image.as_deref(),
            Some("https://cdn.example.com/lead.jpg")
        );
        let t = &d.text_content;
        assert!(t.contains("first paragraph with real content"));
        assert!(t.contains("second paragraph"));
        for gone in ["Home", "copyright", "BUY NOW", "Related links"] {
            assert!(!t.contains(gone), "{gone}");
        }
        let h = &d.content_html;
        assert!(!h.contains("<script") && !h.contains("steal()"));
        assert!(!h.to_lowercase().contains("onclick"));
        assert!(h.contains("<strong>first</strong>"));
        assert!(h.contains("<h1>My Article</h1>"));
        assert!(h.contains(r#"href="https://example.com/more""#));
        assert!(!h.contains("javascript:"));
        assert!(h.contains("bad"));
        assert!(d.word_count > 20);
        let out = answer(d, "https://example.com/post");
        assert_eq!(out["url"], "https://example.com/post");
        assert_eq!(out["truncated"], false);
        assert_eq!(out["estReadMinutes"], 1);
    }

    #[test]
    fn drops_dangerous_and_private_urls() {
        let html = r#"<article><p>x</p>
      <a href="javascript:alert(1)">a</a>
      <a href="data:text/html,nope">b</a>
      <a href="http://169.254.169.254/latest/meta-data/">d</a>
      <a href="http://10.0.0.1/admin">e</a>
      <a href="//127.0.0.1/x">f</a>
      <a href="https://safe.example/ok">g</a>
      <a href="/relative/path">h</a>
      <img src="javascript:alert(2)" alt="i">
      <img src="https://cdn.example/p.png" alt="j"></article>"#;
        let h = extract_article(html, "https://t.test")
            .unwrap()
            .content_html;
        for gone in [
            "javascript:",
            "data:text/html",
            "169.254.169.254",
            "10.0.0.1",
            "127.0.0.1",
        ] {
            assert!(!h.contains(gone), "{gone}");
        }
        assert!(h.contains(r#"href="https://safe.example/ok""#));
        assert!(h.contains(r#"href="/relative/path""#));
        assert!(h.contains(r#"src="https://cdn.example/p.png""#));
    }

    #[test]
    fn strips_media_and_survives_malformed_or_empty_input() {
        let d = extract_article(
            r#"<article><p>keep this</p><object data="x.swf">objdata</object><video><source src="x.mp4"></video><embed src="y"></article>"#,
            "https://t.test",
        )
        .unwrap();
        assert!(d.content_html.contains("keep this"));
        for gone in ["<object", "<video", "<source", "<embed"] {
            assert!(!d.content_html.contains(gone));
        }
        assert!(!d.text_content.contains("objdata"));
        let d =
            extract_article("<html><body><p>orphan <b>bold</p></body>", "https://x.test").unwrap();
        assert!(d.text_content.contains("orphan"));
        assert_eq!(d.title, "https://x.test");
        let d = extract_article("", "https://empty.test").unwrap();
        assert_eq!(d.word_count, 0);
        assert_eq!(answer(d, "https://empty.test")["estReadMinutes"], 1);
    }

    #[test]
    fn safe_url_and_reader_serializer_match_sanitize_ts() {
        assert_eq!(safe_url(Some("javascript:alert(1)")), None);
        assert_eq!(safe_url(Some("data:text/html,<script>")), None);
        for private in [
            "http://localhost/x",
            "http://10.0.0.1/x",
            "http://169.254.169.254/",
            "http://[::1]/",
            "http://[fd12::1]/",
        ] {
            assert_eq!(safe_url(Some(private)), None, "{private}");
        }
        assert_eq!(
            safe_url(Some("https://example.com/a")).as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            safe_url(Some("/relative/path")).as_deref(),
            Some("/relative/path")
        );
        let d = extract_article(
            r#"<main><p>1 < 2 &amp;&amp; 3 > 2 <marquee>scrolly</marquee><img src="http://169.254.169.254/x"></p></main>"#,
            "u",
        )
        .unwrap();
        assert_eq!(
            d.content_html,
            "<p>1 &lt; 2 &amp;&amp; 3 &gt; 2 scrolly<img></p>"
        );
    }

    #[test]
    fn caps_text_and_html_in_utf16_units() {
        let long = "😀".repeat(60_000); // 120 000 UTF-16 units
        let a = Article {
            title: "t".into(),
            byline: None,
            site_name: None,
            published_at: None,
            lead_image: None,
            content_html: "x".repeat(WEB_READ_MAX_HTML + 1),
            text_content: long,
            word_count: 1,
        };
        let out = answer(a, "u");
        assert_eq!(out["truncated"], true);
        assert_eq!(out["contentHtml"], "");
        assert_eq!(
            js::utf16_len(out["textContent"].as_str().unwrap()),
            WEB_READ_MAX_CHARS
        );
        assert!(out.get("byline").is_none());
    }

    #[test]
    fn span_scores_match_collapse_and_trim() {
        let naive = |s: &str| {
            let collapsed: String = s
                .split(js::js_space)
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            js::utf16_len(&collapsed)
        };
        let parts = ["", " ", "a", " a", "a ", "  ab  c ", "\n", "😀 x"];
        for a in parts {
            for b in parts {
                for c in parts {
                    let joined = Span::of_text(a)
                        .join(Span::of_text(b))
                        .join(Span::of_text(c));
                    assert_eq!(joined.core, naive(&format!("{a}{b}{c}")), "{a:?}{b:?}{c:?}");
                }
            }
        }
    }

    #[test]
    fn deep_nesting_is_refused_fast_and_moderate_nesting_reads() {
        let t = std::time::Instant::now();
        let html = format!(
            "{}text{}",
            "<div>".repeat(1_000_000),
            "</div>".repeat(1_000_000)
        );
        assert!(extract_article(&html, "u").is_none());
        let ok = format!("{}text{}", "<div>".repeat(1000), "</div>".repeat(1000));
        assert_eq!(extract_article(&ok, "u").unwrap().text_content, "text");
        // Unclosed paragraphs and list items do not nest.
        let flat = "<p>a<li>b".repeat(50_000);
        assert!(extract_article(&flat, "u").is_some());
        assert!(
            t.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn audit_keeps_host_and_hash_only() {
        let (host, sha) = audit_of("https://example.com:8443/secret?q=1");
        assert_eq!(host, "example.com:8443");
        assert_eq!(sha.len(), 64);
        assert_eq!(audit_of("https://example.com/").0, "example.com");
    }
}
