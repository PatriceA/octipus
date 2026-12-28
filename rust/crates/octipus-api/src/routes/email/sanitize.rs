//! `sanitizeHtmlFragment` (src/core/html/sanitize.ts) for mail: the output
//! is rebuilt from an allowlist of tags and attributes with escaped text, so
//! no script, style element, event handler or non-http(s) URL survives.
//!
//! The parser is html5ever where Node uses htmlparser2; html5ever adds the
//! `html`/`head`/`body` wrappers, which are not allowed tags and so are
//! unwrapped to their children, as htmlparser2's bare tree serializes.

use std::fmt::Write as _;
use std::rc::Rc;

use markup5ever_rcdom::{Handle, NodeData};
use octipus_models::js;

/// Subtrees removed before serialization (`STRIP_TAGS`).
const STRIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "iframe", "svg",
    "math", "button", "input", "select", "textarea", "template", "object", "embed", "video",
    "audio", "source", "track", "param", "picture",
];

/// `EMAIL_ALLOWED_TAGS`.
const ALLOWED: &[&str] = &[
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

const SAFE_CSS_PROPS: &[&str] = &[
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

#[derive(Clone, Copy, Default)]
pub(crate) struct Opts {
    pub(crate) presentational: bool,
    pub(crate) block_remote_images: bool,
}

/// The mail view's options (`{ presentational: true, blockRemoteImages: true }`).
pub(crate) const MAIL: Opts = Opts {
    presentational: true,
    block_remote_images: true,
};

pub(crate) fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(crate) fn escape_attr(s: &str) -> String {
    escape_text(s).replace('"', "&quot;")
}

/// `UNSAFE_CSS_FN`: a resource, script or host-context function, also with
/// whitespace before `(`.
fn unsafe_css_fn(lower: &str) -> bool {
    const FNS: [&str; 9] = [
        "url",
        "expression",
        "image",
        "image-set",
        "cross-fade",
        "element",
        "attr",
        "var",
        "-moz-binding",
    ];
    FNS.iter().any(|f| {
        lower.match_indices(f).any(|(i, _)| {
            lower[i + f.len()..]
                .trim_start_matches(js::js_space)
                .starts_with('(')
        })
    })
}

/// `sanitizeStyle`.
pub(crate) fn sanitize_style(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let mut out = vec![];
    for decl in raw.split(';') {
        let Some(idx) = decl.find(':') else { continue };
        let prop = js::trim(&decl[..idx]).to_lowercase();
        let value = js::trim(&decl[idx + 1..]);
        if !SAFE_CSS_PROPS.contains(&prop.as_str()) || value.is_empty() {
            continue;
        }
        let lv = value.to_lowercase();
        if unsafe_css_fn(&lv)
            || lv.contains("javascript:")
            || lv.contains("@import")
            || lv.contains("/*")
            || lv.contains('<')
            || lv.contains('\\')
        {
            continue;
        }
        out.push(format!("{prop}: {value}"));
    }
    out.join("; ")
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
    let bytes = h.as_bytes();
    let ula = bytes.len() > 4
        && bytes[0] == b'f'
        && matches!(bytes[1], b'c' | b'd')
        && bytes[2].is_ascii_hexdigit()
        && bytes[3].is_ascii_hexdigit()
        && bytes[4] == b':';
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
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    if is_private_host_literal(u.host_str().unwrap_or_default()) {
        return None;
    }
    Some(v.to_owned())
}

fn tag(h: &Handle) -> Option<String> {
    match &h.data {
        NodeData::Element { name, .. } => Some(name.local.to_string().to_ascii_lowercase()),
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

fn strip(root: &Handle) {
    let mut stack = vec![Rc::clone(root)];
    while let Some(n) = stack.pop() {
        n.children
            .borrow_mut()
            .retain(|c| !tag(c).is_some_and(|t| STRIP_TAGS.contains(&t.as_str())));
        // `<template>` content lives apart in html5ever and is never serialized.
        stack.extend(n.children.borrow().iter().cloned());
    }
}

fn attrs_of(n: &Handle, name: &str, o: Opts) -> String {
    let mut attrs = String::new();
    let keys: &[&str] = match name {
        "a" => &["href"],
        "img" => &["src", "alt"],
        _ => &[],
    };
    for key in keys {
        let mut val = attr(n, key);
        if matches!(*key, "href" | "src") {
            val = safe_url(val.as_deref());
        }
        if let Some(val) = val.filter(|v| !v.is_empty()) {
            let shown = if name == "img" && *key == "src" && o.block_remote_images {
                "data-remote-src"
            } else {
                key
            };
            let _ = write!(attrs, " {shown}=\"{}\"", escape_attr(&val));
        }
    }
    if o.presentational {
        let style = sanitize_style(attr(n, "style").as_deref());
        if !style.is_empty() {
            let _ = write!(attrs, " style=\"{}\"", escape_attr(&style));
        }
        for key in layout_attrs(name) {
            if let Some(val) = attr(n, key).filter(|v| !v.is_empty()) {
                let _ = write!(attrs, " {key}=\"{}\"", escape_attr(&val));
            }
        }
    }
    attrs
}

fn serialize(root: &Handle, o: Opts) -> String {
    enum Step {
        Enter(Handle),
        Close(String),
    }
    let mut out = String::new();
    let mut stack: Vec<Step> = root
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
        let Some(name) = tag(&n) else { continue };
        if ALLOWED.contains(&name.as_str()) {
            let _ = write!(out, "<{name}{}>", attrs_of(&n, &name, o));
            if matches!(name.as_str(), "br" | "hr" | "img") {
                continue;
            }
            stack.push(Step::Close(format!("</{name}>")));
        }
        stack.extend(n.children.borrow().iter().rev().cloned().map(Step::Enter));
    }
    out
}

/// `sanitizeHtmlFragment(html, opts)` with the email tag set.
/// Too deeply nested for the parser: only the text stays.
pub(crate) fn sanitize(html: &str, o: Opts) -> String {
    if html.is_empty() {
        return String::new();
    }
    let Some(dom) = crate::html_tree::parse(html) else {
        return escape_text(&crate::routes::mail::parse::html_to_text(html));
    };
    strip(&dom.document);
    js::trim(&serialize(&dom.document, o)).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn very_deep_nesting_leaves_the_text() {
        let html = format!("{}a &lt; b", "<div>".repeat(100_000));
        assert_eq!(sanitize(&html, MAIL), "a &lt; b");
    }

    #[test]
    fn keeps_the_allowlist_and_drops_the_rest() {
        let html = r#"<div onclick="x"><script>alert(1)</script><p align="center" style="color: red; position: fixed; background: url(x)">Hi <b>you</b></p><a href="javascript:alert(1)">no</a><a href="https://x.org/a">yes</a><img src="https://t.example/p.gif" alt="t"><custom>kept text</custom></div>"#;
        assert_eq!(
            sanitize(html, MAIL),
            r#"<div><p style="color: red" align="center">Hi <b>you</b></p><a>no</a><a href="https://x.org/a">yes</a><img data-remote-src="https://t.example/p.gif" alt="t">kept text</div>"#
        );
        assert_eq!(
            sanitize("<p style=\"color:red\">a &amp; b</p>", Opts::default()),
            "<p>a &amp; b</p>"
        );
        assert_eq!(
            sanitize_style(Some("color: red; width: url (x); font-size: 12px")),
            "color: red; font-size: 12px"
        );
        assert!(safe_url(Some("http://169.254.169.254/x")).is_none());
    }
}
