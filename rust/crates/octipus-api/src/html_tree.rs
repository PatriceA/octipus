//! HTML from outside as a tree, with a limit on its nesting.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use html5ever::interface::{Attribute, ElementFlags, NodeOrText, QualName, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use markup5ever_rcdom::{Handle, Node, NodeData, RcDom};

/// Deepest element nesting parsed. html5ever's tree builder scans its stack
/// of open elements on most start tags, so a page nested N deep costs N² (a
/// 5 MB page of `<div>`s would never finish); Node's recursive `textContent`
/// fails on such a page too (a `RangeError`, answered `fetch_failed`).
// ponytail: refuses past 1024 levels where Node fails only past its stack
// (several thousand); Blink flattens past 512, so real pages stay far below.
pub(crate) const MAX_DEPTH: u32 = 1024;
/// Input fed between depth checks.
const CHUNK: usize = 16 * 1024;

type NodePtr = *const markup5ever_rcdom::Node;

/// [`RcDom`] that records each node's depth and notes nesting past [`MAX_DEPTH`].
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

/// Where `node` is in its parent. Searched from the end, where the parser
/// works: [`RcDom`] searches from the start, so a page with N tables in a row
/// cost N².
fn place_of(node: &Handle) -> Option<(Handle, usize)> {
    let weak = node.parent.take()?;
    let parent = weak.upgrade();
    node.parent.set(Some(weak));
    let parent = parent?;
    let at = parent
        .children
        .borrow()
        .iter()
        .rposition(|c| Rc::ptr_eq(c, node))?;
    Some((parent, at))
}

fn take_out(node: &Handle) {
    if let Some((parent, at)) = place_of(node) {
        parent.children.borrow_mut().remove(at);
        node.parent.set(None);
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
        if place_of(element).is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev, child);
        }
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
        let child = match new_node {
            NodeOrText::AppendNode(node) => {
                take_out(&node);
                node
            }
            NodeOrText::AppendText(text) => {
                if let Some((parent, at)) = place_of(sibling)
                    && at > 0
                    && let NodeData::Text { contents } = &parent.children.borrow()[at - 1].data
                {
                    contents.borrow_mut().push_tendril(&text);
                    return;
                }
                Node::new(NodeData::Text {
                    contents: RefCell::new(text),
                })
            }
        };
        if let Some((parent, at)) = place_of(sibling) {
            child.parent.set(Some(Rc::downgrade(&parent)));
            parent.children.borrow_mut().insert(at, child);
        }
    }
    fn add_attrs_if_missing(&self, target: &Handle, attrs: Vec<Attribute>) {
        self.dom.add_attrs_if_missing(target, attrs);
    }
    fn remove_from_parent(&self, target: &Handle) {
        take_out(target);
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
pub(crate) fn parse(html: &str) -> Option<RcDom> {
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
