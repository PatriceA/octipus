//! A small namespace-aware XML tree and Exclusive XML Canonicalization, as
//! `xml-crypto` 6.4 (`ExclusiveCanonicalization`) computes it over an
//! `@xmldom/xmldom` document. Used by the SAML response checks.
//!
//! The parser keeps what canonicalization needs and roxmltree-style parsers
//! drop: element and attribute prefixes as written, and the namespace
//! declarations each element carries. It refuses DTDs (no entity expansion),
//! unbound prefixes and anything not well-formed.

use quick_xml::events::Event;
use quick_xml::reader::Reader;

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

pub(crate) type NodeId = usize;

#[derive(Debug)]
pub(crate) struct Attr {
    pub qname: String,
    pub prefix: Option<String>,
    pub local: String,
    pub ns: Option<String>,
    pub value: String,
}

#[derive(Debug)]
pub(crate) struct Element {
    pub qname: String,
    pub prefix: Option<String>,
    pub local: String,
    pub ns: Option<String>,
    pub attrs: Vec<Attr>,
    /// `xmlns` (`None`) and `xmlns:p` declarations on this element.
    pub ns_decls: Vec<(Option<String>, String)>,
}

#[derive(Debug)]
pub(crate) enum Kind {
    Element(Element),
    Text(String),
    Comment(String),
    Pi { target: String, data: String },
}

#[derive(Debug)]
pub(crate) struct Node {
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub kind: Kind,
}

#[derive(Debug)]
pub(crate) struct Doc {
    pub nodes: Vec<Node>,
    pub root: NodeId,
}

/// Options of one canonicalization run.
#[derive(Default)]
pub(crate) struct C14n<'a> {
    pub with_comments: bool,
    /// `InclusiveNamespaces/@PrefixList` of the transform.
    pub prefix_list: &'a [String],
    /// The enveloped signature, left out of the output.
    pub skip: Option<NodeId>,
}

type Scope = Vec<(Option<String>, String)>;

/// Anybody may send a SAML answer, and what follows goes one call deeper for
/// each level. Real ones have less than twenty levels and namespaces.
const NESTED_MAX: usize = 100;
const NAMESPACES_MAX: usize = 100;

impl Doc {
    /// Parse a document. Line endings are normalised first (XML 1.0 §2.11),
    /// attribute values get §3.3.3 white-space normalisation, character and
    /// predefined entity references are resolved.
    pub fn parse(input: &str) -> Result<Self, String> {
        let text = input.replace("\r\n", "\n").replace('\r', "\n");
        let mut reader = Reader::from_str(&text);
        reader.config_mut().check_end_names = true;
        let mut nodes: Vec<Node> = Vec::new();
        let mut stack: Vec<(NodeId, Scope)> = Vec::new();
        let mut root = None;
        loop {
            let event = reader.read_event().map_err(|e| e.to_string())?;
            match event {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    if stack.is_empty() && root.is_some() {
                        return Err("more than one root element".into());
                    }
                    let parent_scope = stack.last().map(|(_, s)| s.clone()).unwrap_or_default();
                    let (element, scope) = element_from(e, parent_scope)?;
                    if stack.len() >= NESTED_MAX || scope.len() > NAMESPACES_MAX {
                        return Err("too deeply nested or too many namespaces".into());
                    }
                    let id = push(
                        &mut nodes,
                        stack.last().map(|(p, _)| *p),
                        Kind::Element(element),
                    );
                    root.get_or_insert(id);
                    if matches!(event, Event::Start(_)) {
                        stack.push((id, scope));
                    }
                }
                Event::End(_) => {
                    stack.pop();
                }
                Event::Text(t) => {
                    let raw = t.decode().map_err(|e| e.to_string())?;
                    add_text(&mut nodes, &stack, &raw)?;
                }
                Event::GeneralRef(r) => {
                    let ch = match r.resolve_char_ref().map_err(|e| e.to_string())? {
                        Some(c) => c,
                        None => predefined(&r.decode().map_err(|e| e.to_string())?)
                            .ok_or("undeclared entity reference")?,
                    };
                    add_text(&mut nodes, &stack, ch.encode_utf8(&mut [0; 4]))?;
                }
                Event::CData(c) => {
                    let raw = c.decode().map_err(|e| e.to_string())?;
                    add_text(&mut nodes, &stack, &raw)?;
                }
                Event::Comment(c) => {
                    let raw = c.decode().map_err(|e| e.to_string())?.into_owned();
                    push(
                        &mut nodes,
                        stack.last().map(|(p, _)| *p),
                        Kind::Comment(raw),
                    );
                }
                Event::PI(p) => {
                    let target = String::from_utf8_lossy(p.target()).into_owned();
                    let data = String::from_utf8_lossy(p.content()).trim_start().to_owned();
                    push(
                        &mut nodes,
                        stack.last().map(|(p, _)| *p),
                        Kind::Pi { target, data },
                    );
                }
                Event::Decl(_) => {}
                Event::DocType(_) => return Err("DTD is not allowed".into()),
                Event::Eof => break,
            }
        }
        if !stack.is_empty() {
            return Err("unclosed element".into());
        }
        let root = root.ok_or("no root element")?;
        Ok(Self { nodes, root })
    }

    pub fn el(&self, id: NodeId) -> Option<&Element> {
        match &self.nodes.get(id)?.kind {
            Kind::Element(e) => Some(e),
            _ => None,
        }
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id)?.parent
    }

    /// Element children whose local name is `local`, any namespace.
    pub fn children_named(&self, id: NodeId, local: &str) -> Vec<NodeId> {
        self.nodes[id]
            .children
            .iter()
            .copied()
            .filter(|&c| self.el(c).is_some_and(|e| e.local == local))
            .collect()
    }

    /// Elements reached from `id` by successive local-name steps
    /// (`./*[local-name()='a']/*[local-name()='b']…`), in document order.
    pub fn path(&self, id: NodeId, steps: &[&str]) -> Vec<NodeId> {
        steps.iter().fold(vec![id], |set, step| {
            set.iter()
                .flat_map(|&n| self.children_named(n, step))
                .collect()
        })
    }

    /// All element descendants of `id` (not `id` itself), document order.
    pub fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut todo: Vec<NodeId> = self.nodes[id].children.iter().rev().copied().collect();
        while let Some(n) = todo.pop() {
            if self.el(n).is_some() {
                out.push(n);
                todo.extend(self.nodes[n].children.iter().rev());
            }
        }
        out
    }

    pub fn is_descendant_of(&self, node: NodeId, ancestor: NodeId) -> bool {
        let mut cur = self.parent(node);
        while let Some(p) = cur {
            if p == ancestor {
                return true;
            }
            cur = self.parent(p);
        }
        false
    }

    /// `getAttribute(qname)`.
    pub fn attr(&self, id: NodeId, qname: &str) -> Option<&str> {
        self.el(id)?
            .attrs
            .iter()
            .find(|a| a.qname == qname)
            .map(|a| a.value.as_str())
    }

    /// samlify's `textValue`: the direct text children joined, `None` if
    /// there are none.
    pub fn text_value(&self, id: NodeId) -> Option<String> {
        let parts: Vec<&str> = self.nodes[id]
            .children
            .iter()
            .filter_map(|&c| match &self.nodes[c].kind {
                Kind::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        (!parts.is_empty()).then(|| parts.concat())
    }

    /// DOM `textContent`.
    pub fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        for &c in &self.nodes[id].children {
            match &self.nodes[c].kind {
                Kind::Text(t) => out.push_str(t),
                Kind::Element(_) => out.push_str(&self.text_content(c)),
                _ => {}
            }
        }
        out
    }

    /// Exclusive canonical form of the subtree at `id`.
    pub fn exc_c14n(&self, id: NodeId, opts: &C14n<'_>) -> String {
        // `ExclusiveCanonicalization.process`: prefixes of the PrefixList that
        // an ancestor binds are re-declared on the subtree root, unless the
        // subtree declares them itself (`findAncestorNsForElement`).
        let mut injected: Scope = Vec::new();
        if !opts.prefix_list.is_empty() {
            let declared_inside: Vec<&Option<String>> = std::iter::once(id)
                .chain(self.descendants(id))
                .filter_map(|n| self.el(n))
                .flat_map(|e| e.ns_decls.iter().map(|(p, _)| p))
                .collect();
            for (prefix, uri) in self.ancestor_ns(id) {
                if uri.is_empty() || declared_inside.contains(&&prefix) {
                    continue;
                }
                let listed = match &prefix {
                    None => opts.prefix_list.iter().any(|p| p == "#default"),
                    Some(p) => opts.prefix_list.contains(p),
                };
                if listed {
                    injected.push((prefix, uri));
                }
            }
        }
        let mut out = String::new();
        self.render(id, &mut Vec::new(), "", opts, &injected, &mut out);
        out
    }

    /// Namespace declarations of the ancestors, nearest first, one per
    /// prefix.
    fn ancestor_ns(&self, id: NodeId) -> Scope {
        let mut out: Scope = Vec::new();
        let mut cur = self.parent(id);
        while let Some(p) = cur {
            if let Some(e) = self.el(p) {
                for (prefix, uri) in &e.ns_decls {
                    if !out.iter().any(|(q, _)| q == prefix) {
                        out.push((prefix.clone(), uri.clone()));
                    }
                }
            }
            cur = self.parent(p);
        }
        out
    }

    #[allow(clippy::too_many_lines)] // renderNs + renderAttrs + processInner
    fn render(
        &self,
        id: NodeId,
        in_scope: &mut Vec<(String, String)>,
        default_ns: &str,
        opts: &C14n<'_>,
        injected: &Scope,
        out: &mut String,
    ) {
        if Some(id) == opts.skip {
            return;
        }
        let e = match &self.nodes[id].kind {
            Kind::Element(e) => e,
            Kind::Text(t) => return out.push_str(&escape_text(t)),
            Kind::Comment(c) => {
                if opts.with_comments {
                    out.push_str("<!--");
                    out.push_str(&escape_text(c));
                    out.push_str("-->");
                }
                return;
            }
            Kind::Pi { target, data } => {
                out.push_str("<?");
                out.push_str(target);
                if !data.is_empty() {
                    out.push(' ');
                    out.push_str(data);
                }
                out.push_str("?>");
                return;
            }
        };
        // Declarations on this element, with the injected ones on the
        // subtree root (`setAttributeNS` replaces a declaration of the same
        // prefix).
        let mut decls: Scope = e.ns_decls.clone();
        for (prefix, uri) in injected {
            match decls.iter_mut().find(|(p, _)| p == prefix) {
                Some(slot) if prefix.is_some() => slot.1.clone_from(uri),
                Some(_) => {}
                None => decls.push((prefix.clone(), uri.clone())),
            }
        }
        let listed = |p: &str| opts.prefix_list.iter().any(|x| x == p);
        let mut render_ns: Vec<(String, String)> = Vec::new();
        let mut bind = |prefix: &str, uri: &str, in_scope: &mut Vec<(String, String)>| {
            if !is_prefix_in_scope(in_scope, prefix, uri) {
                render_ns.push((prefix.to_owned(), uri.to_owned()));
                in_scope.push((prefix.to_owned(), uri.to_owned()));
            }
        };
        if let Some(p) = &e.prefix {
            bind(p, e.ns.as_deref().unwrap_or_default(), in_scope);
        }
        let current_default = if e.prefix.is_some() {
            decls
                .iter()
                .find(|(p, _)| p.is_none())
                .map_or(default_ns, |(_, u)| u.as_str())
        } else {
            e.ns.as_deref().unwrap_or_default()
        };
        let mut new_default = default_ns;
        let mut head = String::new();
        if (e.prefix.is_none() || listed("#default")) && default_ns != current_default {
            new_default = current_default;
            head.push_str(" xmlns=\"");
            head.push_str(&escape_attr(new_default));
            head.push('"');
        }
        for (prefix, uri) in &decls {
            if let Some(p) = prefix
                && listed(p)
            {
                bind(p, uri, in_scope);
            }
        }
        for a in &e.attrs {
            if let Some(p) = &a.prefix
                && p != "xml"
            {
                bind(p, a.ns.as_deref().unwrap_or_default(), in_scope);
            }
        }
        render_ns.sort_by(|a, b| locale_cmp(&a.0, &b.0));
        out.push('<');
        out.push_str(&e.qname);
        out.push_str(&head);
        for (p, uri) in &render_ns {
            out.push_str(" xmlns:");
            out.push_str(p);
            out.push_str("=\"");
            out.push_str(&escape_attr(uri));
            out.push('"');
        }
        let mut attrs: Vec<&Attr> = e.attrs.iter().collect();
        attrs.sort_by(|a, b| attr_cmp(a, b));
        for a in attrs {
            out.push(' ');
            out.push_str(&a.qname);
            out.push_str("=\"");
            out.push_str(&escape_attr(&a.value));
            out.push('"');
        }
        out.push('>');
        let new_default = new_default.to_owned();
        for &c in &self.nodes[id].children {
            let mut scope = in_scope.clone();
            self.render(c, &mut scope, &new_default, opts, &Vec::new(), out);
        }
        out.push_str("</");
        out.push_str(&e.qname);
        out.push('>');
    }
}

fn push(nodes: &mut Vec<Node>, parent: Option<NodeId>, kind: Kind) -> NodeId {
    let id = nodes.len();
    nodes.push(Node {
        parent,
        children: Vec::new(),
        kind,
    });
    if let Some(p) = parent {
        nodes[p].children.push(id);
    }
    id
}

/// Text inside the root joins the previous text node (CDATA and references
/// included, as a DOM `normalize()` would); outside it only white space is
/// allowed and dropped.
fn add_text(nodes: &mut Vec<Node>, stack: &[(NodeId, Scope)], text: &str) -> Result<(), String> {
    let Some(&(parent, _)) = stack.last() else {
        if text.chars().all(|c| matches!(c, ' ' | '\t' | '\n')) {
            return Ok(());
        }
        return Err("text outside the root element".into());
    };
    if let Some(&last) = nodes[parent].children.last()
        && let Kind::Text(t) = &mut nodes[last].kind
    {
        t.push_str(text);
        return Ok(());
    }
    push(nodes, Some(parent), Kind::Text(text.to_owned()));
    Ok(())
}

fn split_qname(qname: &str) -> (Option<String>, String) {
    match qname.split_once(':') {
        Some((p, l)) => (Some(p.to_owned()), l.to_owned()),
        None => (None, qname.to_owned()),
    }
}

fn lookup(scope: &Scope, prefix: Option<&str>) -> Option<String> {
    if prefix == Some("xml") {
        return Some(XML_NS.to_owned());
    }
    scope
        .iter()
        .rev()
        .find(|(p, _)| p.as_deref() == prefix)
        .map(|(_, u)| u.clone())
        .filter(|u| !u.is_empty())
}

fn element_from(
    e: &quick_xml::events::BytesStart<'_>,
    mut scope: Scope,
) -> Result<(Element, Scope), String> {
    let qname = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    let mut ns_decls = Vec::new();
    let mut raw_attrs = Vec::new();
    for attr in e.attributes().with_checks(true) {
        let attr = attr.map_err(|e| e.to_string())?;
        let name = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
        let value = attr_value(&String::from_utf8_lossy(&attr.value))?;
        if name == "xmlns" {
            ns_decls.push((None, value));
        } else if let Some(p) = name.strip_prefix("xmlns:") {
            if value.is_empty() {
                return Err("prefix undeclaration is not allowed in XML 1.0".into());
            }
            ns_decls.push((Some(p.to_owned()), value));
        } else {
            raw_attrs.push((name, value));
        }
    }
    scope.extend(ns_decls.iter().cloned());
    let (prefix, local) = split_qname(&qname);
    let ns = lookup(&scope, prefix.as_deref());
    if prefix.is_some() && ns.is_none() {
        return Err(format!("unbound prefix in {qname}"));
    }
    let mut attrs = Vec::new();
    for (name, value) in raw_attrs {
        let (prefix, local) = split_qname(&name);
        // Unprefixed attributes are in no namespace.
        let ns = match &prefix {
            Some(p) => {
                Some(lookup(&scope, Some(p)).ok_or_else(|| format!("unbound prefix in {name}"))?)
            }
            None => None,
        };
        attrs.push(Attr {
            qname: name,
            prefix,
            local,
            ns,
            value,
        });
    }
    Ok((
        Element {
            qname,
            prefix,
            local,
            ns,
            attrs,
            ns_decls,
        },
        scope,
    ))
}

/// Attribute value: white-space characters become spaces, then references
/// are resolved (so `&#xA;` stays a line feed).
fn attr_value(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find(['&', '<', '\t', '\n']) {
        out.push_str(&rest[..i]);
        let c = rest.as_bytes()[i];
        rest = &rest[i + 1..];
        match c {
            b'<' => return Err("'<' in attribute value".into()),
            b'\t' | b'\n' => out.push(' '),
            _ => {
                let end = rest.find(';').ok_or("unterminated reference")?;
                let name = &rest[..end];
                rest = &rest[end + 1..];
                let ch = if let Some(hex) = name.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = name.strip_prefix('#') {
                    dec.parse().ok().and_then(char::from_u32)
                } else {
                    predefined(name)
                };
                out.push(ch.ok_or("bad reference in attribute value")?);
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn predefined(name: &str) -> Option<char> {
    Some(match name {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "apos" => '\'',
        "quot" => '"',
        _ => return None,
    })
}

fn is_prefix_in_scope(scope: &[(String, String)], prefix: &str, uri: &str) -> bool {
    scope
        .iter()
        .rev()
        .find(|(p, _)| p == prefix)
        .is_some_and(|(_, u)| u == uri)
}

/// `encodeSpecialCharactersInText`.
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            c => out.push(c),
        }
    }
    out
}

/// `encodeSpecialCharactersInAttribute`.
fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#xD;"),
            '\n' => out.push_str("&#xA;"),
            '\t' => out.push_str("&#x9;"),
            c => out.push(c),
        }
    }
    out
}

/// `attrCompare`: attributes without a namespace first, then by namespace
/// URI + local name in UTF-16 code-unit order.
fn attr_cmp(a: &Attr, b: &Attr) -> std::cmp::Ordering {
    match (&a.ns, &b.ns) {
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        _ => {
            let key = |x: &Attr| format!("{}{}", x.ns.as_deref().unwrap_or("null"), x.local);
            key(a).encode_utf16().cmp(key(b).encode_utf16())
        }
    }
}

/// `String.prototype.localeCompare` for namespace prefixes (`NCName`s) under
/// the root collation: `_` < `-` < `.` < digits < letters, letters compared
/// case-insensitively first, then lower case before upper case.
// ponytail: ASCII collation only; other characters fall back to code point
// order. Use an ICU collator if non-ASCII prefixes ever matter.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn primary(c: char) -> u32 {
        match c {
            '_' => 1,
            '-' => 2,
            '.' => 3,
            '0'..='9' => 10 + u32::from(c) - u32::from('0'),
            'a'..='z' | 'A'..='Z' => 100 + u32::from(c.to_ascii_lowercase()) - u32::from('a'),
            c => 1000 + u32::from(c),
        }
    }
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| {
            a.chars()
                .map(|c| c.is_ascii_uppercase())
                .cmp(b.chars().map(|c| c.is_ascii_uppercase()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c14n(xml: &str, path: &[&str], prefix_list: &[String]) -> String {
        let doc = Doc::parse(xml).unwrap();
        let id = *doc.path(doc.root, path).first().unwrap();
        doc.exc_c14n(
            id,
            &C14n {
                prefix_list,
                ..C14n::default()
            },
        )
    }

    #[test]
    fn renders_visibly_used_namespaces_only() {
        let xml = r#"<r:Root xmlns:r="urn:r" xmlns:a="urn:a" xmlns:unused="urn:u"><r:Child b="2" a:x="1" a="&#xA;&lt;"><![CDATA[x<y]]>&amp;z</r:Child></r:Root>"#;
        assert_eq!(
            c14n(xml, &["Child"], &[]),
            r#"<r:Child xmlns:a="urn:a" xmlns:r="urn:r" a="&#xA;&lt;" b="2" a:x="1">x&lt;y&amp;z</r:Child>"#
        );
    }

    #[test]
    fn default_namespace_and_prefix_list() {
        let xml = r#"<Root xmlns="urn:d" xmlns:xs="urn:xs"><Child t="xs:string"><g:G xmlns:g="urn:g"/></Child></Root>"#;
        assert_eq!(
            c14n(xml, &["Child"], &[]),
            r#"<Child xmlns="urn:d" t="xs:string"><g:G xmlns:g="urn:g"></g:G></Child>"#
        );
        assert_eq!(
            c14n(xml, &["Child"], &["xs".to_owned()]),
            r#"<Child xmlns="urn:d" xmlns:xs="urn:xs" t="xs:string"><g:G xmlns:g="urn:g"></g:G></Child>"#
        );
    }

    #[test]
    fn comments_line_endings_and_skip() {
        let xml = "<a><!--c--><b>1\r\n2</b><s/></a>";
        let doc = Doc::parse(xml).unwrap();
        let skip = doc.path(doc.root, &["s"])[0];
        assert_eq!(
            doc.exc_c14n(
                doc.root,
                &C14n {
                    skip: Some(skip),
                    ..C14n::default()
                }
            ),
            "<a><b>1\n2</b></a>"
        );
        assert_eq!(
            doc.exc_c14n(
                doc.root,
                &C14n {
                    with_comments: true,
                    ..C14n::default()
                }
            ),
            "<a><!--c--><b>1\n2</b><s></s></a>"
        );
    }

    #[test]
    fn refuses_what_nobody_writes() {
        let nested = |n: usize| "<a>".repeat(n) + &"</a>".repeat(n);
        assert!(Doc::parse(&nested(NESTED_MAX)).is_ok());
        assert!(Doc::parse(&nested(50_000)).is_err());
        let names = (0..500).fold(String::new(), |all, i| format!("{all} xmlns:n{i}='u'"));
        assert!(Doc::parse(&format!("<a{names}/>")).is_err());
    }

    #[test]
    fn refuses_dtd_unbound_prefix_and_junk() {
        assert!(Doc::parse(r#"<!DOCTYPE a [<!ENTITY x "y">]><a>&x;</a>"#).is_err());
        assert!(Doc::parse("<p:a/>").is_err());
        assert!(Doc::parse("<a/><b/>").is_err());
        assert!(Doc::parse("<a>").is_err());
        assert!(Doc::parse("<a></b>").is_err());
        assert!(Doc::parse(r#"<a x="1" x="2"/>"#).is_err());
    }

    #[test]
    fn locale_order_of_prefixes() {
        let mut v = vec!["b", "B", "a", "_z", "1", "ds", "Ab"];
        v.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(v, ["_z", "1", "a", "Ab", "b", "B", "ds"]);
    }
}
