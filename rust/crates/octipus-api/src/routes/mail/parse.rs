//! src/core/mail/parse.ts: a raw message (RFC 822) turned into what
//! `mail_messages` stores, and its attachments for a download.
//!
//! The MIME parser is `mail-parser` where Node uses `mailparser`. Both
//! decode headers (RFC 2047), transfer encodings and charsets; on mail the
//! two libraries read differently (a broken boundary, a part with no type),
//! the bodies can differ slightly. Attachments are the parts outside the
//! message's text and HTML bodies, minus those inside a `multipart/related`
//! (mailparser's `related`, an inline image of the HTML), in MIME order.
//!
//! HTML goes through the email sanitizer (src/core/html/sanitize.ts,
//! `presentational` and `blockRemoteImages`), on html5ever where Node uses
//! htmlparser2 (see `routes/plugin_host/web.rs` on how the trees differ).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::LazyLock;

use html5ever::interface::{Attribute, ElementFlags, NodeOrText, QualName, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use mail_parser::{Address, HeaderValue, MessageParser, MimeHeaders, PartType};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use octipus_models::js;
use regex::Regex;
use serde_json::{Value, json};

/// Longest plain-text body stored; the raw message keeps the rest.
pub(crate) const BODY_TEXT_MAX: usize = 200_000;
const BODY_HTML_MAX: usize = 500_000;
const SNIPPET_MAX: usize = 200;
const SUBJECT_MAX: usize = 500;
const ADDRESSES_MAX: usize = 100;

/// `ParsedMessage`; addresses are `MailAddress` JSON, `date` epoch ms.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub message_id_header: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub from: Option<Value>,
    pub reply_to: Vec<Value>,
    pub to: Vec<Value>,
    pub cc: Vec<Value>,
    pub subject: String,
    pub date: Option<i64>,
    pub text: String,
    pub html: Option<String>,
    pub snippet: String,
    /// `StoredAttachment[]`: `{ filename, contentType, size }`.
    pub attachments: Vec<Value>,
}

/// One attachment with its bytes.
pub(crate) struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub content: Vec<u8>,
}

/// A static pattern: a failure is a programming error the tests catch.
pub(super) fn rx(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("{e}"))
}

fn utf16_cut(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// `storable`: Postgres keeps no NUL in `text`/`jsonb` (a Rust string holds
/// no lone surrogate, the other half of Node's rule).
pub(crate) fn storable(s: &str) -> String {
    s.replace('\0', "")
}

fn address_list(value: Option<&Address<'_>>) -> Vec<Value> {
    let mut out = vec![];
    let mut push = |name: Option<&str>, address: Option<&str>| {
        let Some(address) = address.filter(|a| !a.is_empty()) else {
            return;
        };
        let address = storable(utf16_cut(address, 320));
        out.push(match name.filter(|n| !n.is_empty()) {
            Some(n) => json!({ "name": storable(utf16_cut(n, 200)), "address": address }),
            None => json!({ "address": address }),
        });
    };
    match value {
        Some(Address::List(list)) => {
            for a in list {
                push(a.name.as_deref(), a.address.as_deref());
            }
        }
        Some(Address::Group(groups)) => {
            for g in groups {
                for a in &g.addresses {
                    push(a.name.as_deref(), a.address.as_deref());
                }
            }
        }
        None => {}
    }
    out.truncate(ADDRESSES_MAX);
    out
}

/// `clean(value, max)`: line breaks to spaces, trimmed, capped; `None` when empty.
fn clean(value: Option<&str>, max: usize) -> Option<String> {
    static BREAKS: LazyLock<Regex> = LazyLock::new(|| rx(r"[\r\n]+"));
    let v = BREAKS.replace_all(value?, " ");
    let v = js::trim(&v);
    (!v.is_empty()).then(|| storable(utf16_cut(v, max)))
}

/// mailparser keeps message ids with their angle brackets; mail-parser drops them.
fn bracket(id: &str) -> String {
    if id.starts_with('<') {
        id.to_owned()
    } else {
        format!("<{id}>")
    }
}

fn ids(value: &HeaderValue<'_>) -> Vec<String> {
    match value {
        HeaderValue::Text(t) => vec![bracket(t)],
        HeaderValue::TextList(l) => l.iter().map(|t| bracket(t)).collect(),
        _ => vec![],
    }
}

/// `htmlToText`: readable text of a message with no plain-text part.
pub(crate) fn html_to_text(html: &str) -> String {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| rx(r"(?is)<script.*?</script>"));
    static STYLE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?is)<style.*?</style>"));
    static BREAK: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)<br\s*/?>|</(p|div|li|tr|h[1-6])>"));
    static TAG: LazyLock<Regex> = LazyLock::new(|| rx(r"<[^>]+>"));
    static BLANKS: LazyLock<Regex> = LazyLock::new(|| rx(r"[ \t]+"));
    static PARAS: LazyLock<Regex> = LazyLock::new(|| rx(r"\n\s*\n+"));
    // ponytail: two passes for `<(script|style)…</\1>` (the regex crate has no backreference).
    let s = SCRIPT.replace_all(html, " ");
    let s = STYLE.replace_all(&s, " ");
    let s = BREAK.replace_all(&s, "\n");
    let s = TAG.replace_all(&s, " ");
    let s = s
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    let s = BLANKS.replace_all(&s, " ");
    let s = PARAS.replace_all(&s, "\n\n");
    js::trim(&s).to_owned()
}

/// `snippetOf`: one line of preview.
pub(crate) fn snippet_of(text: &str) -> String {
    let flat = text
        .split(js::js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if js::utf16_len(&flat) > SNIPPET_MAX {
        format!("{}…", utf16_cut(&flat, SNIPPET_MAX - 1))
    } else {
        flat
    }
}

/// The attachment parts in order: not a body part, not inside `multipart/related`.
fn attachment_parts<'a>(m: &'a mail_parser::Message<'a>) -> Vec<&'a mail_parser::MessagePart<'a>> {
    let mut related = vec![false; m.parts.len()];
    for (i, part) in m.parts.iter().enumerate() {
        if let PartType::Multipart(children) = &part.body {
            let inside = related[i] || part.is_content_type("multipart", "related");
            for &c in children {
                if let Some(r) = related.get_mut(c as usize) {
                    *r = inside;
                }
            }
        }
    }
    m.attachments
        .iter()
        .filter(|&&id| !related.get(id as usize).copied().unwrap_or(false))
        .filter_map(|&id| m.parts.get(id as usize))
        .collect()
}

fn content_type(part: &mail_parser::MessagePart<'_>) -> String {
    part.content_type().map_or_else(
        || "application/octet-stream".to_owned(),
        |ct| match &ct.c_subtype {
            Some(sub) => format!("{}/{}", ct.c_type, sub).to_lowercase(),
            None => ct.c_type.to_lowercase(),
        },
    )
}

fn filename(part: &mail_parser::MessagePart<'_>) -> String {
    storable(utf16_cut(
        part.attachment_name().unwrap_or("attachment"),
        255,
    ))
}

/// `parseRawMessage`: never fails on malformed mail.
pub(crate) fn parse_raw_message(raw: &[u8]) -> Parsed {
    // mail-parser gives up only on an empty input, where mailparser reads an empty message.
    let Some(m) = MessageParser::default().parse(raw) else {
        return Parsed::default();
    };
    let join = |ids: &[u32], html: bool| {
        let parts: Vec<&str> = ids
            .iter()
            .filter_map(|&id| m.parts.get(id as usize))
            .filter_map(|p| match (&p.body, html) {
                (PartType::Text(t), false) | (PartType::Html(t), true) => Some(t.as_ref()),
                _ => None,
            })
            .collect();
        parts.join("\n")
    };
    let raw_text = join(&m.text_body, false);
    let raw_html = join(&m.html_body, true);
    let html = (!raw_html.is_empty())
        .then(|| sanitize_email_html(utf16_cut(&raw_html, BODY_HTML_MAX * 2)))
        .flatten()
        .map(|h| utf16_cut(&h, BODY_HTML_MAX).to_owned())
        .filter(|h| !h.is_empty());
    let text = if js::trim(&raw_text).is_empty() {
        html_to_text(&raw_html)
    } else {
        raw_text
    };
    let text = storable(utf16_cut(&text, BODY_TEXT_MAX));
    let references = ids(m.references()).join(" ");
    let references = js::trim(&references);
    Parsed {
        message_id_header: clean(m.message_id().map(bracket).as_deref(), 998),
        in_reply_to: clean(ids(m.in_reply_to()).first().map(String::as_str), 998),
        references: (!references.is_empty()).then(|| storable(utf16_cut(references, 4000))),
        from: address_list(m.from()).into_iter().next(),
        reply_to: address_list(m.reply_to()),
        to: address_list(m.to()),
        cc: address_list(m.cc()),
        subject: clean(m.subject(), SUBJECT_MAX).unwrap_or_default(),
        date: m
            .date()
            .filter(|d| d.is_valid())
            .map(|d| d.to_timestamp() * 1000),
        snippet: snippet_of(&text),
        text,
        html: html.map(|h| storable(&h)),
        attachments: attachment_parts(&m)
            .into_iter()
            .map(|p| {
                json!({ "filename": filename(p), "contentType": content_type(p), "size": p.contents().len() })
            })
            .collect(),
    }
}

/// `attachmentsOf`: the attachments in the order [`parse_raw_message`] lists them.
pub(crate) fn attachments_of(raw: &[u8]) -> Vec<Attachment> {
    let Some(m) = MessageParser::default().parse(raw) else {
        return vec![];
    };
    attachment_parts(&m)
        .into_iter()
        .map(|p| Attachment {
            filename: filename(p),
            content_type: content_type(p),
            content: p.contents().to_vec(),
        })
        .collect()
}

/// The `Date` header of a message's headers, epoch ms (`headerDate`).
pub(crate) fn header_date(headers: &[u8]) -> Option<i64> {
    MessageParser::default()
        .parse_headers(headers)
        .and_then(|m| {
            m.date()
                .filter(|d| d.is_valid())
                .map(|d| d.to_timestamp() * 1000)
        })
}

// ── sanitize.ts, email mode ─────────────────────────────────────────────

const STRIP_TAGS: [&str; 24] = [
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "iframe", "svg",
    "math", "button", "input", "select", "textarea", "template", "object", "embed", "video",
    "audio", "source", "track", "param", "picture",
];

/// `EMAIL_ALLOWED_TAGS`.
const ALLOWED_TAGS: [&str; 31] = [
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
    "div",
    "span",
];

/// `PRESENTATIONAL_ATTRS`.
fn layout_attrs(tag: &str) -> &'static [&'static str] {
    match tag {
        "img" => &["width", "height", "align"],
        "table" => &[
            "width",
            "height",
            "align",
            "bgcolor",
            "border",
            "cellpadding",
            "cellspacing",
        ],
        "td" | "th" => &[
            "width", "height", "align", "valign", "bgcolor", "colspan", "rowspan",
        ],
        "tr" => &["align", "valign", "bgcolor", "height"],
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => &["align"],
        _ => &[],
    }
}

const SAFE_CSS_PROPS: [&str; 51] = [
    "color",
    "background-color",
    "font",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "font-variant",
    "text-align",
    "text-decoration",
    "text-transform",
    "text-indent",
    "line-height",
    "letter-spacing",
    "word-spacing",
    "white-space",
    "direction",
    "margin",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "border",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-color",
    "border-style",
    "border-width",
    "border-radius",
    "border-collapse",
    "border-spacing",
    "width",
    "max-width",
    "min-width",
    "height",
    "max-height",
    "min-height",
    "display",
    "vertical-align",
    "text-overflow",
    "overflow",
    "list-style",
    "list-style-type",
    "list-style-position",
];

/// `sanitizeStyle`.
fn sanitize_style(raw: Option<&str>) -> String {
    static UNSAFE_FN: LazyLock<Regex> = LazyLock::new(|| {
        rx(r"(?i)(?:url|expression|image|image-set|cross-fade|element|attr|var|-moz-binding)\s*\(")
    });
    let mut out = vec![];
    for decl in raw.unwrap_or_default().split(';') {
        let Some(idx) = decl.find(':') else { continue };
        let prop = js::trim(&decl[..idx]).to_lowercase();
        let value = js::trim(&decl[idx + 1..]);
        if !SAFE_CSS_PROPS.contains(&prop.as_str()) || value.is_empty() {
            continue;
        }
        let lv = value.to_lowercase();
        if UNSAFE_FN.is_match(&lv)
            || ["javascript:", "@import", "/*", "<", "\\"]
                .iter()
                .any(|bad| lv.contains(bad))
        {
            continue;
        }
        out.push(format!("{prop}: {value}"));
    }
    out.join("; ")
}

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
        if a == 0
            || a == 10
            || a == 127
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 169 && b == 254)
            || (a == 100 && (64..=127).contains(&b))
        {
            return true;
        }
    }
    let b = h.as_bytes();
    let ula = b.len() > 4
        && b[0] == b'f'
        && matches!(b[1], b'c' | b'd')
        && b[2].is_ascii_hexdigit()
        && b[3].is_ascii_hexdigit()
        && b[4] == b':';
    h == "::1" || h.starts_with("fe80:") || ula
}

/// `safeUrl`.
fn safe_url(raw: Option<&str>) -> Option<String> {
    let v = js::trim(raw?);
    if v.is_empty() {
        return None;
    }
    let base = url::Url::parse("https://sanitize.invalid/").ok()?;
    let u = url::Url::options().base_url(Some(&base)).parse(v).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || is_private_host_literal(u.host_str().unwrap_or_default())
    {
        return None;
    }
    Some(v.to_owned())
}

fn tag(h: &Handle) -> Option<&str> {
    match &h.data {
        NodeData::Element { name, .. } => Some(&*name.local),
        _ => None,
    }
}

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

/// `sanitizeHtmlFragment(html, { presentational: true, blockRemoteImages: true })`.
/// `None` for HTML nested past [`MAX_DEPTH`].
pub(crate) fn sanitize_email_html(html: &str) -> Option<String> {
    enum Step {
        Enter(Handle),
        Close(String),
    }
    if html.is_empty() {
        return Some(String::new());
    }
    let dom = parse(html)?;
    let mut out = String::new();
    let mut stack: Vec<Step> = dom
        .document
        .children
        .borrow()
        .iter()
        .rev()
        .cloned()
        .map(Step::Enter)
        .collect();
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
        if STRIP_TAGS.contains(&name.as_str()) {
            continue;
        }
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
                    let shown = if name == "img" && *key == "src" {
                        "data-remote-src"
                    } else {
                        key
                    };
                    let _ = write!(attrs, " {shown}=\"{}\"", escape_attr(&val));
                }
            }
            let style = sanitize_style(attr(&n, "style").as_deref());
            if !style.is_empty() {
                let _ = write!(attrs, " style=\"{}\"", escape_attr(&style));
            }
            for key in layout_attrs(&name) {
                if let Some(val) = attr(&n, key).filter(|v| !v.is_empty()) {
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
    Some(js::trim(&out).to_owned())
}

// ── Parsing, bounded (as routes/plugin_host/web.rs) ─────────────────────

// ponytail: a copy of web.rs's bounded sink; one shared module when a third user appears.
const MAX_DEPTH: u32 = 1024;
const CHUNK: usize = 16 * 1024;

type NodePtr = *const markup5ever_rcdom::Node;

#[derive(Default)]
struct Bounded {
    dom: RcDom,
    depth: RefCell<HashMap<NodePtr, u32>>,
    deep: Cell<bool>,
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

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED: &[u8] = b"Message-ID: <m1@x.org>\r\nIn-Reply-To: <p@x.org>\r\nReferences: <a@x.org> <p@x.org>\r\nFrom: \"Ann B\" <ann@x.org>\r\nTo: bob@x.org, Team: c@x.org, d@x.org;\r\nSubject: =?utf-8?B?SGVsbG8gd29ybGQ=?=\r\nDate: Tue, 15 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: multipart/related; boundary=\"b2\"\r\n\r\n--b2\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p style=\"color: red; position: fixed\" onclick=\"x()\">Hi <img src=\"https://t.example/p.gif\"><script>bad()</script></p>\r\n--b2\r\nContent-Type: image/png\r\nContent-ID: <i1>\r\nContent-Transfer-Encoding: base64\r\n\r\naGk=\r\n--b2--\r\n--b1\r\nContent-Type: application/pdf; name=\"r.pdf\"\r\nContent-Disposition: attachment; filename=\"r.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nUERGIQ==\r\n--b1--\r\n";

    #[test]
    fn a_message_parses_like_node() {
        let p = parse_raw_message(MIXED);
        assert_eq!(p.message_id_header.as_deref(), Some("<m1@x.org>"));
        assert_eq!(p.in_reply_to.as_deref(), Some("<p@x.org>"));
        assert_eq!(p.references.as_deref(), Some("<a@x.org> <p@x.org>"));
        assert_eq!(
            p.from,
            Some(json!({ "name": "Ann B", "address": "ann@x.org" }))
        );
        assert_eq!(p.to.len(), 3);
        assert_eq!(p.subject, "Hello world");
        assert_eq!(p.date, Some(1_797_328_800_000));
        assert_eq!(
            p.html.as_deref(),
            Some(r#"<p style="color: red">Hi <img data-remote-src="https://t.example/p.gif"></p>"#)
        );
        // No text part: the HTML read as text.
        assert_eq!(p.text, "Hi");
        // The inline image of the HTML is `related`: only the PDF is listed.
        assert_eq!(
            p.attachments,
            [json!({ "filename": "r.pdf", "contentType": "application/pdf", "size": 4 })]
        );
        let a = attachments_of(MIXED);
        assert_eq!((a.len(), a[0].content.as_slice()), (1, b"PDF!".as_slice()));
        assert_eq!(parse_raw_message(b"").subject, "");
    }

    #[test]
    fn text_helpers_match_node() {
        assert_eq!(
            html_to_text("<style>x</style><p>a &amp;lt; b</p><br/>c\n\n\n d"),
            "a &lt; b\n\nc\n\n d"
        );
        assert_eq!(snippet_of(&"x ".repeat(150)).encode_utf16().count(), 200);
        assert_eq!(
            sanitize_style(Some("color: red; background: url(x); width:1px")),
            "color: red; width: 1px"
        );
        assert_eq!(sanitize_email_html(&"<div>".repeat(2000)), None);
    }
}
