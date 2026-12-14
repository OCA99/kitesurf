// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! DOM reads: selectors, node info, serialization, and tree walks.

use std::panic;

use blitz_dom::node::{ChildIds, ElementData};
use blitz_dom::{local_name, ns, BaseDocument, LocalName, Namespace, Node, NodeData};
use blitz_traits::NodeId;
use wasm_bindgen::prelude::*;

use crate::{DomHandle, LayoutMode, NodeHandleMap};
use crate::dom::cdp::{
    check_node_budget, check_subtree_budget, describe_attributes, describe_node,
    describe_node_identity, subtree_size, AttributeList, Subtree, SubtreeBudgetError,
    SUBTREE_BUDGET_BYTES,
};

/// The outcomes `nodeInfo` distinguishes, for reads that mirror it.
pub(crate) enum NodeRead<T> {
    /// The id names no live node; `nodeInfo` throws.
    Missing,
    /// The document is mutably borrowed; `nodeInfo` returns null.
    Busy,
    Read(T),
}

/// Matches `describe_node_identity` (`nodeType === ELEMENT_NODE`).
fn is_dom_element(node: &Node) -> bool {
    matches!(
        node.data,
        NodeData::Element(_) | NodeData::AnonymousBlock(_)
    )
}

fn simple_ascii_tag_selector(selector: &str) -> Option<&str> {
    let trimmed = selector.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'));
    let bytes = trimmed.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(trimmed)
    } else {
        None
    }
}

fn query_selector_all_by_tag(doc: &BaseDocument, root: NodeId, tag: &str) -> Vec<NodeId> {
    let Some(root_node) = doc.get_node(root) else {
        return Vec::new();
    };
    let exact_atom = LocalName::from(tag);
    // HTML elements match the lowercased tag, foreign (SVG/MathML) ones the exact case. A tag with
    // no ASCII uppercase lowercases to itself, so one atom serves both without a second allocation.
    let lower_atom = if tag.bytes().any(|b| b.is_ascii_uppercase()) {
        Some(LocalName::from(tag.to_ascii_lowercase().as_str()))
    } else {
        None
    };
    let html_atom = lower_atom.as_ref().unwrap_or(&exact_atom);
    let html_ns = ns!(html);
    let mut stack: Vec<NodeId> = root_node.children().iter().rev().collect();
    let mut out = Vec::new();
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if let NodeData::Element(ref el) = node.data {
            let target = if *el.namespace() == html_ns {
                html_atom
            } else {
                &exact_atom
            };
            if &el.name.local == target {
                out.push(id);
            }
        }
        stack.extend(node.children().iter().rev());
    }
    out
}

/// A budget error as JS, or null when the reply fits.
fn budget_error_json(error: Option<SubtreeBudgetError>) -> Result<JsValue, JsError> {
    let Some(error) = error else {
        return Ok(JsValue::NULL);
    };
    serde_wasm_bindgen::to_value(&error).map_err(|e| JsError::new(&e.to_string()))
}

/// The reply-budget error for `root`'s subtree, when the document and handle map can be borrowed.
fn subtree_budget_error(
    dom: &DomHandle,
    root: NodeId,
    subtree: Subtree,
) -> Option<SubtreeBudgetError> {
    let doc = dom.doc.try_borrow().ok()?;
    let handles = dom.node_handles.borrow();
    let error = check_subtree_budget(&doc, root, &dom.base_url, subtree, &handles);
    drop(handles);
    drop(doc);
    error
}

/// The reply-budget error for `root`'s own description, without its children.
fn node_budget_error(dom: &DomHandle, root: NodeId) -> Option<SubtreeBudgetError> {
    let doc = dom.doc.try_borrow().ok()?;
    let handles = dom.node_handles.borrow();
    let error = check_node_budget(&doc, root, &dom.base_url, &handles);
    drop(handles);
    drop(doc);
    error
}

fn find_html_title(doc: &BaseDocument) -> Option<&Node> {
    let mut stack = vec![doc.root_node().id()];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if let Some(el) = node.element_data() {
            if el.name.local == local_name!("title") && *el.namespace() == ns!(html) {
                return Some(node);
            }
        }
        stack.extend(node.children().iter().rev());
    }
    None
}

fn find_title<'a>(doc: &'a BaseDocument) -> Option<&'a Node> {
    let is = |n: &Node, local: LocalName, ns: Namespace| {
        n.element_data()
            .is_some_and(|el| el.name.local == local && *el.namespace() == ns)
    };
    let elements = |n: &Node| -> Vec<&'a Node> {
        n.children()
            .iter()
            .filter_map(|id| doc.get_node(id))
            .filter(|c| c.element_data().is_some())
            .collect()
    };
    let svg_title = |svg: &Node| -> Option<&'a Node> {
        elements(svg)
            .into_iter()
            .find(|n| is(n, local_name!("title"), ns!(svg)))
    };
    let root = elements(doc.root_node()).into_iter().next()?;
    if is(root, local_name!("svg"), ns!(svg)) {
        return svg_title(root);
    }
    find_html_title(doc).or_else(|| {
        let body = elements(root)
            .into_iter()
            .find(|n| is(n, local_name!("body"), ns!(html)))?;
        match elements(body).as_slice() {
            [only] if is(only, local_name!("svg"), ns!(svg)) => svg_title(only),
            _ => None,
        }
    })
}

// Pre-order with an explicit stack, as write_outer_html: page-chosen depth must not
// overflow the wasm call stack.
fn collect_preorder(
    doc: &BaseDocument,
    start: NodeId,
    out: &mut Vec<u32>,
    node_handles: &mut NodeHandleMap,
    with_pseudos: bool,
) {
    let mut stack: Vec<NodeId> = Vec::new();
    let push_children = |id: NodeId, stack: &mut Vec<NodeId>| {
        let Some(node) = doc.get_node(id) else {
            return;
        };
        let after = if with_pseudos {
            node.pe_by_index(0)
        } else {
            None
        };
        let before = if with_pseudos {
            node.pe_by_index(1)
        } else {
            None
        };
        stack.extend(after);
        stack.extend(node.children().into_iter().rev());
        stack.extend(before);
    };
    push_children(start, &mut stack);
    while let Some(id) = stack.pop() {
        out.push(node_handles.external_for(id));
        push_children(id, &mut stack);
    }
}

pub(crate) fn collect_descendants(
    doc: &BaseDocument,
    start: NodeId,
    out: &mut Vec<u32>,
    node_handles: &mut NodeHandleMap,
) {
    collect_preorder(doc, start, out, node_handles, false);
}

pub(crate) fn collect_descendants_with_pseudos(
    doc: &BaseDocument,
    start: NodeId,
    out: &mut Vec<u32>,
    node_handles: &mut NodeHandleMap,
) {
    collect_preorder(doc, start, out, node_handles, true);
}

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

// With scripting on, the parser keeps <noscript> content as text, so it serializes unescaped
// like the other raw-text elements; with it off, its children are real nodes.
fn is_raw_text_element(local: &str, scripting: bool) -> bool {
    matches!(
        local,
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
    ) || (scripting && local == "noscript")
}

pub(crate) fn has_layout_data(node: &Node) -> bool {
    matches!(
        node.data,
        NodeData::Element(_) | NodeData::AnonymousBlock(_) | NodeData::Document(_)
    )
}

/// The node and every ancestor generate a box, and the chain reaches the document root.
/// display_constructed_as persists from the style flush, so it stays valid mid-measure
/// (unlike primary_styles).
pub(crate) fn generates_box(doc: &BaseDocument, node: &Node) -> bool {
    let no_box = |d: ::style::values::specified::box_::Display| {
        use style::values::specified::box_::{DisplayInside, DisplayOutside};
        d.outside() == DisplayOutside::None && d.inside() == DisplayInside::None
    };
    if no_box(node.display_constructed_as()) {
        return false;
    }
    let root_id = doc.root_node().id();
    if node.id() == root_id {
        return true;
    }
    let mut cur = node.parent_id();
    while let Some(pid) = cur {
        let Some(p) = doc.get_node(pid) else { break };
        if p.is_element() && no_box(p.display_constructed_as()) {
            return false;
        }
        if pid == root_id {
            return true;
        }
        cur = p.parent_id();
    }
    false
}

enum SerializeStep<'a> {
    Open(&'a Node),
    RawText(&'a str),
    Close(&'a str),
}

/// A step of a serialization that resumes across calls, so it holds ids rather than borrows.
#[derive(Clone, Copy)]
enum StreamStep {
    Open(NodeId),
    RawText(NodeId),
    Close(NodeId),
    Markup(&'static str),
}

/// Where [`write_node_open`] queues the children and end tag still to write.
trait StepStack<'a> {
    fn open(&mut self, node: &'a Node);
    /// A text child of a raw-text element, written as it is rather than escaped.
    fn raw_text(&mut self, node: &'a Node, text: &'a str);
    fn close(&mut self, node: &'a Node, local: &'a str);
    /// Fixed markup that belongs to no node, such as a declarative shadow root's template tags.
    fn markup(&mut self, s: &'static str);
}

impl<'a> StepStack<'a> for Vec<SerializeStep<'a>> {
    fn open(&mut self, node: &'a Node) {
        self.push(SerializeStep::Open(node));
    }
    fn raw_text(&mut self, _node: &'a Node, text: &'a str) {
        self.push(SerializeStep::RawText(text));
    }
    fn close(&mut self, _node: &'a Node, local: &'a str) {
        self.push(SerializeStep::Close(local));
    }
    fn markup(&mut self, s: &'static str) {
        self.push(SerializeStep::RawText(s));
    }
}

impl<'a> StepStack<'a> for Vec<StreamStep> {
    fn open(&mut self, node: &'a Node) {
        self.push(StreamStep::Open(node.id()));
    }
    fn raw_text(&mut self, node: &'a Node, _text: &'a str) {
        self.push(StreamStep::RawText(node.id()));
    }
    fn close(&mut self, node: &'a Node, _local: &'a str) {
        self.push(StreamStep::Close(node.id()));
    }
    fn markup(&mut self, s: &'static str) {
        self.push(StreamStep::Markup(s));
    }
}

// `Markup` is what outerHTML returns: the attributes as they are. `Snapshot` also carries the
// checkedness a script or a click set, for a reader that parses the text into a new document.
#[derive(Clone, Copy, PartialEq)]
enum HtmlForm {
    Markup,
    Snapshot,
}

#[derive(Clone, Copy)]
struct HtmlContext<'a> {
    doc: &'a BaseDocument,
    form: HtmlForm,
    scripting: bool,
    templates: &'a TemplateContents,
    // getHTML's shadow roots to write as declarative `<template shadowrootmode>` children.
    shadow_roots: Option<&'a ShadowRootsMarkup>,
}

/// A shadow root's options, written as the attributes of its declarative template.
#[derive(Clone, Copy)]
pub(crate) struct ShadowRootMarkup {
    closed: bool,
    delegates_focus: bool,
    serializable: bool,
    clonable: bool,
}

pub(crate) type ShadowRootsMarkup = std::collections::HashMap<NodeId, ShadowRootMarkup>;

impl ShadowRootMarkup {
    /// Flag bits from JS: closed (1), delegatesFocus (2), serializable (4), clonable (8).
    fn from_bits(bits: u8) -> Self {
        Self {
            closed: bits & 1 != 0,
            delegates_focus: bits & 2 != 0,
            serializable: bits & 4 != 0,
            clonable: bits & 8 != 0,
        }
    }

    /// The template's start tag, in the attribute order of the HTML serialization algorithm.
    fn start_tag(self) -> [&'static str; 5] {
        let pick = |on: bool, s: &'static str| if on { s } else { "" };
        [
            if self.closed {
                "<template shadowrootmode=\"closed\""
            } else {
                "<template shadowrootmode=\"open\""
            },
            pick(self.delegates_focus, " shadowrootdelegatesfocus=\"\""),
            pick(self.serializable, " shadowrootserializable=\"\""),
            pick(self.clonable, " shadowrootclonable=\"\""),
            ">",
        ]
    }
}

/// The shadow root of `host` that this serialization writes, if any.
fn shadow_root_to_write<'a>(
    cx: HtmlContext<'a>,
    host: &Node,
) -> Option<(&'a Node, ShadowRootMarkup)> {
    let roots = cx.shadow_roots?;
    let id = host.attached_shadow_root_id()?;
    Some((cx.doc.get_node(id)?, *roots.get(&id)?))
}

pub(crate) type TemplateContents = std::collections::HashMap<NodeId, NodeId>;

/// The children to write for `node`: a moved template's content, or none for a template this
/// walk already entered (in `entered`), which means the content holds its own template.
pub(crate) fn serialized_children<'a>(
    doc: &'a BaseDocument,
    templates: &TemplateContents,
    node: &'a Node,
    entered: &mut Vec<NodeId>,
) -> Option<ChildIds<'a>> {
    let is_template = || {
        node.element_data()
            .is_some_and(|data| data.name.local == local_name!("template"))
    };
    if templates.is_empty() || !is_template() {
        return Some(node.children());
    }
    let Some(contents) = templates.get(&node.id()).and_then(|&id| doc.get_node(id)) else {
        return Some(node.children());
    };
    if entered.contains(&node.id()) {
        return None;
    }
    entered.push(node.id());
    Some(contents.children())
}

/// Serializer output. A [`ByteCount`] pass sizes the `String` exactly, because growing a
/// document-sized `String` by doubling raised the Wasm high-water mark by about twice its size.
trait HtmlSink {
    fn push_str(&mut self, s: &str);
    fn push(&mut self, ch: char) {
        self.push_str(ch.encode_utf8(&mut [0; 4]));
    }
}

impl HtmlSink for String {
    #[inline]
    fn push_str(&mut self, s: &str) {
        String::push_str(self, s);
    }
    #[inline]
    fn push(&mut self, ch: char) {
        String::push(self, ch);
    }
}

struct ByteCount(usize);

impl HtmlSink for ByteCount {
    #[inline]
    fn push_str(&mut self, s: &str) {
        self.0 += s.len();
    }
    #[inline]
    fn push(&mut self, ch: char) {
        self.0 += ch.len_utf8();
    }
}

/// `outerHTML` of `node`; a document serializes its children.
fn write_node_outer_html<'a, S: HtmlSink>(cx: HtmlContext<'a>, node: &'a Node, out: &mut S) {
    let mut entered = Vec::new();
    if matches!(node.data, NodeData::Document(_)) {
        for cid in node.children() {
            if let Some(c) = cx.doc.get_node(cid) {
                write_outer_html(cx, c, out, &mut entered);
            }
        }
    } else {
        write_outer_html(cx, node, out, &mut entered);
    }
}

fn write_inner_html<'a, S: HtmlSink>(cx: HtmlContext<'a>, node: &'a Node, out: &mut S) {
    let raw_text = match &node.data {
        NodeData::Element(data) => is_raw_text_element(&data.name.local, cx.scripting),
        _ => false,
    };
    let mut entered = Vec::new();
    if let Some((root, markup)) = shadow_root_to_write(cx, node) {
        for part in markup.start_tag() {
            out.push_str(part);
        }
        for cid in root.children() {
            if let Some(c) = cx.doc.get_node(cid) {
                write_outer_html(cx, c, out, &mut entered);
            }
        }
        out.push_str("</template>");
    }
    let Some(children) = serialized_children(cx.doc, cx.templates, node, &mut entered) else {
        return;
    };
    for cid in children {
        if let Some(c) = cx.doc.get_node(cid) {
            match &c.data {
                NodeData::Text(t) if raw_text => out.push_str(&t.content),
                _ => write_outer_html(cx, c, out, &mut entered),
            }
        }
    }
}

/// Runs the same writer twice: once to count bytes, then into a `String` with that capacity
/// plus `spare` bytes.
fn serialize_exact<'a>(
    cx: HtmlContext<'a>,
    node: &'a Node,
    count: fn(HtmlContext<'a>, &'a Node, &mut ByteCount),
    write: fn(HtmlContext<'a>, &'a Node, &mut String),
    spare: usize,
) -> String {
    let mut bytes = ByteCount(0);
    count(cx, node, &mut bytes);
    let mut out = String::with_capacity(bytes.0 + spare);
    write(cx, node, &mut out);
    debug_assert_eq!(out.len(), bytes.0);
    out
}

/// Whether `s` matches the JS regex `/^(?:\s|<!--(?:(?!-->)[\s\S])*-->)*<!doctype\b/i`, the
/// page-script source scan: whitespace and comments, each comment ending at its first `-->`.
pub(crate) fn matches_leading_doctype(s: &str) -> bool {
    leading_doctype(s, true) == Some(true)
}

/// [`matches_leading_doctype`] where `s` may be only a prefix (`complete` false) of the input;
/// `None` when that prefix is too short to decide.
fn leading_doctype(s: &str, complete: bool) -> Option<bool> {
    // "<!doctype" plus the byte that must not continue the word.
    const LOOKAHEAD: usize = 10;
    // Running out of input decides only when `s` is the whole input.
    let undecided = if complete { Some(false) } else { None };
    let bytes = s.as_bytes();
    let mut i = 0;
    loop {
        let rest = &bytes[i..];
        if !complete && rest.len() < LOOKAHEAD {
            return None;
        }
        if rest.len() >= 9
            && rest[..9].eq_ignore_ascii_case(b"<!doctype")
            && !rest
                .get(9)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return Some(true);
        }
        if rest.starts_with(b"<!--") {
            // The body starts after the opener, so `<!---->` is one empty comment.
            let Some(end) = rest[4..].windows(3).position(|w| w == b"-->") else {
                return undecided;
            };
            i += 4 + end + 3;
            continue;
        }
        match s[i..].chars().next() {
            Some(ch) if is_js_whitespace(ch) => i += ch.len_utf8(),
            Some(_) => return Some(false),
            None => return undecided,
        }
    }
}

/// JS `\s` outside Unicode mode.
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

// An explicit stack, not recursion: a deeply nested DOM overflowed the wasm call stack.
fn write_outer_html<'a, S: HtmlSink>(
    cx: HtmlContext<'a>,
    node: &'a Node,
    out: &mut S,
    entered: &mut Vec<NodeId>,
) {
    let mut stack = vec![SerializeStep::Open(node)];
    while let Some(step) = stack.pop() {
        match step {
            SerializeStep::Open(node) => write_node_open(cx, node, out, &mut stack, entered),
            SerializeStep::RawText(text) => out.push_str(text),
            SerializeStep::Close(local) => {
                out.push_str("</");
                out.push_str(local);
                out.push('>');
            }
        }
    }
}

fn push_children<'a>(
    doc: &'a BaseDocument,
    children: ChildIds<'a>,
    raw_text: bool,
    stack: &mut impl StepStack<'a>,
) {
    for cid in children.iter().rev() {
        if let Some(c) = doc.get_node(cid) {
            match &c.data {
                NodeData::Text(text) if raw_text => stack.raw_text(c, &text.content),
                _ => stack.open(c),
            }
        }
    }
}

fn write_node_open<'a, S: HtmlSink>(
    cx: HtmlContext<'a>,
    node: &'a Node,
    out: &mut S,
    stack: &mut impl StepStack<'a>,
    entered: &mut Vec<NodeId>,
) {
    use blitz_dom::node::{Attribute, SpecialElementData};
    let doc = cx.doc;
    match &node.data {
        NodeData::Document(_) | NodeData::ShadowRoot(_) => {
            push_children(doc, node.children(), false, stack)
        }
        NodeData::Comment { contents } => {
            out.push_str("<!--");
            out.push_str(contents);
            out.push_str("-->");
        }
        NodeData::Text(data) => {
            escape_text_content(&data.content, out);
        }
        NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
            let local: &str = &data.name.local;
            out.push('<');
            out.push_str(local);
            // Checkedness lives outside the attributes, so a snapshot writes it as one and
            // drops the attribute it replaces; outerHTML never reflects it, as in a browser.
            let live_checked = match cx.form {
                HtmlForm::Markup => None,
                HtmlForm::Snapshot => match data.special_data() {
                    SpecialElementData::CheckboxInput(checked) => Some(*checked),
                    _ => None,
                },
            };
            if live_checked == Some(true) {
                out.push_str(" checked=\"\"");
            }
            for attr in data.attrs.iter() {
                let Attribute { name, value, .. } = attr;
                if live_checked.is_some() && &*name.local == "checked" {
                    continue;
                }
                out.push(' ');
                // A foreign attribute keeps its prefix: xlink:href is not href. The parser gives a
                // bare xmlns the empty prefix, which must not become ":xmlns".
                if let Some(prefix) = attr.prefix().map(|p| &**p).filter(|p| !p.is_empty()) {
                    out.push_str(prefix);
                    out.push(':');
                }
                out.push_str(&name.local);
                out.push_str("=\"");
                escape_attr_value(value, out);
                out.push('"');
            }
            out.push('>');

            let is_void = VOID_ELEMENTS.contains(&local);
            if is_void {
                return;
            }

            stack.close(node, local);
            let raw_text = is_raw_text_element(local, cx.scripting);
            if let Some(children) = serialized_children(doc, cx.templates, node, entered) {
                push_children(doc, children, raw_text, stack);
            }
            // A host's declarative template comes before its children; the stack runs backwards.
            if let Some((root, markup)) = shadow_root_to_write(cx, node) {
                stack.markup("</template>");
                push_children(doc, root.children(), false, stack);
                for &part in markup.start_tag().iter().rev() {
                    if !part.is_empty() {
                        stack.markup(part);
                    }
                }
            }
        }
    }
}

// The HTML serialization of an attribute value. `<` and `>` are escaped too, as browsers do,
// so that a value is not mistaken for markup when the serialized text is parsed again.
fn escape_attr_value<S: HtmlSink>(s: &str, out: &mut S) {
    // The bytes that can start an escape: & " < >, and 0xC2, which leads U+00A0 in UTF-8.
    // A table costs one load a byte where a match on five values costs a comparison each.
    const ESCAPES: [bool; 256] = {
        let mut table = [false; 256];
        let mut i = 0;
        let bytes = *b"&\"<>\xC2";
        while i < bytes.len() {
            table[bytes[i] as usize] = true;
            i += 1;
        }
        table
    };
    let bytes = s.as_bytes();
    let (mut start, mut at) = (0, 0);
    while at < bytes.len() {
        if !ESCAPES[bytes[at] as usize] {
            at += 1;
            continue;
        }
        let (entity, width) = match bytes[at] {
            b'&' => ("&amp;", 1),
            b'"' => ("&quot;", 1),
            b'<' => ("&lt;", 1),
            b'>' => ("&gt;", 1),
            _ if bytes.get(at + 1) == Some(&0xA0) => ("&nbsp;", 2),
            _ => {
                at += 1;
                continue;
            }
        };
        out.push_str(&s[start..at]);
        out.push_str(entity);
        at += width;
        start = at;
    }
    out.push_str(&s[start..]);
}

fn escape_text_content<S: HtmlSink>(s: &str, out: &mut S) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{00a0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

/// Serialized bytes that JS copies out in bounded chunks. The buffer is freed on the call after
/// the last chunk, once JS has copied that chunk.
#[wasm_bindgen]
pub struct OuterHtmlBytes {
    bytes: Vec<u8>,
    read: usize,
    len: usize,
}

impl OuterHtmlBytes {
    pub(crate) fn from_vec(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        OuterHtmlBytes {
            bytes,
            read: 0,
            len,
        }
    }
}

#[wasm_bindgen]
impl OuterHtmlBytes {
    #[wasm_bindgen(getter, js_name = "byteLength")]
    pub fn byte_length(&self) -> usize {
        self.len
    }

    /// Up to `max` (at least 1) further bytes; empty once everything has been read.
    #[wasm_bindgen(js_name = "nextChunk")]
    pub fn next_chunk(&mut self, max: usize) -> &[u8] {
        self.next_chunk_inner(max)
    }
}

impl OuterHtmlBytes {
    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn next_chunk_inner(&mut self, max: usize) -> &[u8] {
        if self.read == self.bytes.len() {
            self.bytes = Vec::new();
            self.read = 0;
        }
        let start = self.read;
        self.read = self.bytes.len().min(start.saturating_add(max.max(1)));
        &self.bytes[start..self.read]
    }
}

// Enough of the output's start to find the marker and settle the leading-doctype check.
const STREAM_PREFIX_BYTES: usize = 64 * 1024;

#[allow(deprecated)] // std's SipHasher is the only keyed hasher without a new dependency.
pub(crate) type OutputHasher = std::hash::SipHasher;

#[allow(deprecated)]
pub(crate) fn output_hasher(key: (u64, u64)) -> OutputHasher {
    std::hash::SipHasher::new_with_keys(key.0, key.1)
}

pub(crate) fn output_hash_key() -> Result<(u64, u64), getrandom::Error> {
    let mut key = [0u8; 16];
    getrandom::getrandom(&mut key)?;
    let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] = key;
    Ok((
        u64::from_le_bytes([a, b, c, d, e, f, g, h]),
        u64::from_le_bytes([i, j, k, l, m, n, o, p]),
    ))
}

/// First serialization pass: length, keyed hash, first marker offset and the output's start.
struct Probe<'m> {
    len: usize,
    hasher: OutputHasher,
    marker: &'m [u8],
    // Knuth-Morris-Pratt state: failure table and bytes of the marker matched so far.
    failure: Vec<usize>,
    matched: usize,
    marker_at: Option<usize>,
    prefix: String,
}

impl<'m> Probe<'m> {
    fn new(marker: &'m str, key: (u64, u64)) -> Self {
        let marker = marker.as_bytes();
        Probe {
            len: 0,
            hasher: output_hasher(key),
            marker,
            failure: failure_table(marker),
            matched: 0,
            marker_at: None,
            prefix: String::new(),
        }
    }

    fn find_marker(&mut self, bytes: &[u8]) {
        for (offset, &b) in bytes.iter().enumerate() {
            while self.matched > 0 && b != self.marker[self.matched] {
                self.matched = self.failure[self.matched - 1];
            }
            if b == self.marker[self.matched] {
                self.matched += 1;
            }
            if self.matched == self.marker.len() {
                self.marker_at = Some(self.len + offset + 1 - self.marker.len());
                return;
            }
        }
    }
}

/// Knuth-Morris-Pratt failure table: the longest proper border of each prefix of `marker`.
fn failure_table(marker: &[u8]) -> Vec<usize> {
    let mut failure = vec![0; marker.len()];
    let mut matched = 0;
    for i in 1..marker.len() {
        while matched > 0 && marker[i] != marker[matched] {
            matched = failure[matched - 1];
        }
        if marker[i] == marker[matched] {
            matched += 1;
        }
        failure[i] = matched;
    }
    failure
}

impl HtmlSink for Probe<'_> {
    fn push_str(&mut self, s: &str) {
        std::hash::Hasher::write(&mut self.hasher, s.as_bytes());
        let room = STREAM_PREFIX_BYTES.saturating_sub(self.prefix.len());
        if room > 0 {
            let mut take = room.min(s.len());
            while !s.is_char_boundary(take) {
                take -= 1;
            }
            self.prefix.push_str(&s[..take]);
        }
        if !self.marker.is_empty() && self.marker_at.is_none() {
            self.find_marker(s.as_bytes());
        }
        self.len += s.len();
    }
}

/// Second pass: the output with `cut` bytes at raw offset `at` replaced by `insert`, queued in
/// `pending` for JS to take. The raw bytes are hashed again to compare with the first pass.
struct StreamSink {
    pending: Vec<u8>,
    // Bytes at the start of `pending` already returned; compacted lazily, so a large node is
    // not shifted down on every chunk.
    taken: usize,
    hasher: OutputHasher,
    raw_pos: usize,
    at: usize,
    cut: usize,
    insert: Vec<u8>,
    inserted: bool,
}

impl HtmlSink for StreamSink {
    fn push_str(&mut self, s: &str) {
        std::hash::Hasher::write(&mut self.hasher, s.as_bytes());
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            if !self.inserted && self.raw_pos >= self.at {
                self.pending.extend_from_slice(&self.insert);
                self.inserted = true;
            }
            let taken = self.copy_before_next_edit(rest);
            rest = &rest[taken..];
            self.raw_pos += taken;
        }
    }
}

impl StreamSink {
    /// Copies what `rest` holds before the next edit point and returns how many bytes that took:
    /// up to the cut, nothing inside it, then everything after it.
    fn copy_before_next_edit(&mut self, rest: &[u8]) -> usize {
        let pos = self.raw_pos;
        if pos < self.at {
            let taken = rest.len().min(self.at - pos);
            self.pending.extend_from_slice(&rest[..taken]);
            return taken;
        }
        if pos < self.at + self.cut {
            return rest.len().min(self.at + self.cut - pos);
        }
        self.pending.extend_from_slice(rest);
        rest.len()
    }

    fn unread(&self) -> usize {
        self.pending.len() - self.taken
    }

    /// Drops what earlier pulls returned, once it is at least half of `pending`. JS has copied
    /// those bytes by the next pull.
    fn compact(&mut self) {
        if self.taken * 2 >= self.pending.len() {
            self.pending.drain(..self.taken);
            self.taken = 0;
        }
    }

    fn take(&mut self, n: usize) -> &[u8] {
        let start = self.taken;
        self.taken += n;
        &self.pending[start..self.taken]
    }

    fn clear(&mut self) {
        self.pending = Vec::new();
        self.taken = 0;
    }
}

/// `outerHTML` serialized as JS pulls it, so Wasm holds about one chunk or one text node,
/// whichever is larger, rather than the page. Page JS can change the DOM between pulls; the
/// stream then ends short, and the caller must discard the bytes and serialize in one go.
#[wasm_bindgen]
pub struct OuterHtmlStream {
    stack: Vec<StreamStep>,
    scripting: bool,
    sink: StreamSink,
    expected_hash: u64,
    expected_raw_len: usize,
    len: usize,
    emitted: usize,
    torn: bool,
    // The templates whose content this walk has entered, kept across pulls so the stream makes the
    // same choices as the one-pass serialization.
    entered: Vec<NodeId>,
}

impl OuterHtmlStream {
    /// Runs serialization steps until `max` bytes are pending or the tree is done.
    fn fill(&mut self, doc: &BaseDocument, templates: &TemplateContents, max: usize) {
        while self.sink.unread() < max {
            let Some(step) = self.stack.pop() else {
                return;
            };
            match step {
                StreamStep::Open(id) => match doc.get_node(id) {
                    Some(node) => {
                        let cx = HtmlContext {
                            doc,
                            form: HtmlForm::Markup,
                            scripting: self.scripting,
                            templates,
                            shadow_roots: None,
                        };
                        let (sink, stack) = (&mut self.sink, &mut self.stack);
                        write_node_open(cx, node, sink, stack, &mut self.entered)
                    }
                    None => {
                        self.torn = true;
                        return;
                    }
                },
                StreamStep::RawText(id) => match doc.get_node(id).map(|n| &n.data) {
                    Some(NodeData::Text(text)) => self.sink.push_str(&text.content),
                    _ => {
                        self.torn = true;
                        return;
                    }
                },
                StreamStep::Markup(s) => self.sink.push_str(s),
                StreamStep::Close(id) => match doc.get_node(id).and_then(|n| n.element_data()) {
                    Some(data) => {
                        self.sink.push_str("</");
                        self.sink.push_str(&data.name.local);
                        self.sink.push('>');
                    }
                    None => {
                        self.torn = true;
                        return;
                    }
                },
            }
        }
    }
}

#[wasm_bindgen]
impl OuterHtmlStream {
    #[wasm_bindgen(getter, js_name = "byteLength")]
    pub fn byte_length(&self) -> usize {
        self.len
    }

    /// Up to `max` (at least 1) further bytes of `dom`'s output; empty once `byteLength` bytes
    /// were returned. If the tree changed since the first pass, the last chunk is withheld, so
    /// a torn stream always ends short of `byteLength`.
    #[wasm_bindgen(js_name = "nextChunk")]
    pub fn next_chunk(&mut self, dom: &DomHandle, max: usize) -> &[u8] {
        self.next_chunk_inner(dom, max)
    }
}

impl OuterHtmlStream {
    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn next_chunk_inner(&mut self, dom: &DomHandle, max: usize) -> &[u8] {
        let remaining = self.len - self.emitted;
        if remaining == 0 || self.torn {
            self.sink.clear();
            return &[];
        }
        self.sink.compact();
        let want = max.max(1).min(remaining);
        let Ok(doc) = dom.doc.try_borrow() else {
            return self.tear();
        };
        let templates = dom.template_contents.borrow();
        self.fill(&doc, &templates, want);
        let last = want == remaining;
        if last {
            // One byte past the end shows whether the tree now serializes longer.
            self.fill(&doc, &templates, want + 1);
        }
        drop(doc);
        let n = want.min(self.sink.unread());
        if self.torn || n == 0 || (last && !self.ends_consistently(n)) {
            return self.tear();
        }
        self.emitted += n;
        self.sink.take(n)
    }
}

impl OuterHtmlStream {
    /// Whether taking the `n` pending bytes ends the output exactly as the first pass saw it.
    fn ends_consistently(&self, n: usize) -> bool {
        n == self.len - self.emitted
            && self.stack.is_empty()
            && self.sink.unread() == n
            && self.sink.raw_pos == self.expected_raw_len
            && std::hash::Hasher::finish(&self.sink.hasher) == self.expected_hash
    }

    fn tear(&mut self) -> &'static [u8] {
        self.torn = true;
        self.stack = Vec::new();
        self.sink.clear();
        &[]
    }
}

#[wasm_bindgen]
impl DomHandle {
    /// Starts [`OuterHtmlStream`] with the marker and doctype rule of `outerHTMLBytes`. Returns
    /// `None` when the stream cannot apply that rule from the output's start; use
    /// `outerHTMLBytes` then.
    #[wasm_bindgen(js_name = "outerHTMLStream")]
    pub fn outer_html_stream(
        &self,
        node_id: u32,
        marker: &str,
        doctype: &str,
    ) -> Option<OuterHtmlStream> {
        self.outer_html_stream_inner(node_id, marker, doctype)
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn outer_html_stream_inner(
        &self,
        node_id: u32,
        marker: &str,
        doctype: &str,
    ) -> Option<OuterHtmlStream> {
        let internal_id = self.resolve_node_id(node_id)?;
        let doc = self.doc.try_borrow().ok()?;
        let node = doc.get_node(internal_id)?;

        // First pass: the output's length, keyed hash, first marker offset and its start.
        let key = output_hash_key().ok()?;
        let mut probe = Probe::new(marker, key);
        let templates = self.template_contents.borrow();
        let cx = HtmlContext {
            doc: &doc,
            form: HtmlForm::Markup,
            scripting: self.scripting,
            templates: &templates,
            shadow_roots: None,
        };
        write_node_outer_html(cx, node, &mut probe);
        drop(doc);

        let (at, cut, insert) = marker_edit(&probe, marker, doctype)?;
        let len = probe.len - cut + insert.len();
        Some(OuterHtmlStream {
            stack: vec![StreamStep::Open(internal_id)],
            scripting: self.scripting,
            sink: StreamSink {
                pending: Vec::new(),
                taken: 0,
                hasher: output_hasher(key),
                raw_pos: 0,
                at,
                cut,
                inserted: insert.is_empty(),
                insert,
            },
            expected_hash: std::hash::Hasher::finish(&probe.hasher),
            expected_raw_len: probe.len,
            len,
            emitted: 0,
            torn: false,
            entered: Vec::new(),
        })
    }
}

/// Where the streamed output removes `marker` and, unless the output already starts with a
/// doctype after spaces and comments, inserts `doctype`: `(at, cut, insert)`. `None` when the
/// marker or the leading-doctype answer lies past the prefix the probe kept.
fn marker_edit(probe: &Probe<'_>, marker: &str, doctype: &str) -> Option<(usize, usize, Vec<u8>)> {
    let Some(at) = probe.marker_at else {
        return Some((usize::MAX, 0, Vec::new()));
    };
    let prefix = &probe.prefix;
    if at + marker.len() > prefix.len() {
        return None;
    }

    let stripped = [&prefix[..at], &prefix[at + marker.len()..]].concat();
    let complete = prefix.len() == probe.len;
    let keep = doctype.is_empty() || leading_doctype(&stripped, complete)?;
    let insert = if keep {
        Vec::new()
    } else {
        doctype.as_bytes().to_vec()
    };
    Some((at, marker.len(), insert))
}

#[wasm_bindgen]
impl DomHandle {
    #[wasm_bindgen(js_name = "title")]
    pub fn title(&self) -> String {
        match self.doc.try_borrow() {
            Ok(d) => find_title(&d).map(|n| n.text_content()).unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    #[wasm_bindgen(js_name = "baseURL")]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Update the document URL; its fragment decides which element `:target` matches. Returns
    /// `false` for an unparseable URL, leaving the document unchanged.
    #[wasm_bindgen(js_name = "setUrl")]
    pub fn set_url(&mut self, url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let document_url = parsed.to_string();
        let Ok(mut doc) = self.doc.try_borrow_mut() else {
            return false;
        };
        doc.set_url(parsed);
        drop(doc);
        self.base_url = document_url;
        self.layout_dirty.set(true);
        true
    }

    /// The document base URL that the engine's own fetches resolve element URLs against: the
    /// first `<base href>`, else `baseURL()`. A borrowed document reports `baseURL()`.
    #[wasm_bindgen(js_name = "documentBaseURL")]
    pub fn document_base_url(&self) -> String {
        match self.doc.try_borrow_mut() {
            Ok(mut d) => {
                let doc: &mut BaseDocument = d.as_mut();
                doc.sync_base_url();
                let url = doc.base_url().to_string();
                drop(d);
                url
            }
            Err(_) => self.base_url.clone(),
        }
    }

    /// The URL the engine requested for a `<link rel=stylesheet>`, which keys its fetched text.
    /// It stays put when `<base href>` changes later. `undefined` before the link loads.
    #[wasm_bindgen(js_name = "linkedStylesheetURL")]
    pub fn linked_stylesheet_url(&self, node_id: u32) -> Option<String> {
        let internal_id = self.resolve_node_id(node_id)?;
        let doc = self.doc.try_borrow().ok()?;
        let base: &BaseDocument = doc.as_ref();
        let url = base.linked_stylesheet_url(internal_id).map(str::to_string);
        drop(doc);
        url
    }

    /// Whether the stylesheet owned by `node_id` is disabled through the CSSOM or its
    /// `<link disabled>` / `<style disabled>` state. `false` when the node owns no sheet.
    #[wasm_bindgen(js_name = "styleSheetDisabled")]
    pub fn style_sheet_disabled(&self, node_id: u32) -> bool {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return false;
        };
        let Ok(doc) = self.doc.try_borrow() else {
            return false;
        };
        doc.as_ref().stylesheet_disabled(internal_id)
    }

    /// Set the disabled flag of the stylesheet owned by `node_id`. A disabled sheet stays
    /// associated with its owner but leaves the cascade. Returns `false` when the node owns
    /// no stylesheet, as before the linked sheet has loaded.
    #[wasm_bindgen(js_name = "setStyleSheetDisabled")]
    pub fn set_style_sheet_disabled(&self, node_id: u32, disabled: bool) -> bool {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return false;
        };
        let changed = {
            let Ok(mut doc) = self.doc.try_borrow_mut() else {
                return false;
            };
            let changed = doc.as_ref().stylesheet_disabled(internal_id) != disabled;
            if !doc.as_mut().set_stylesheet_disabled(internal_id, disabled) {
                return false;
            }
            changed
        };
        self.layout_dirty.set(true);
        // The stylist is dirty, but a cached computed style only recomputes for a node with a
        // restyle hint: a sheet that leaves the cascade has to damage the tree explicitly.
        if changed {
            self.force_full_restyle();
        }
        true
    }

    /// Moves whenever the first connected `<base href>` can change, so callers re-resolve
    /// `baseURI` only then. Any connected move counts; -1 means the document is borrowed.
    #[wasm_bindgen(js_name = "baseEpoch")]
    pub fn base_epoch(&self) -> f64 {
        self.doc
            .try_borrow()
            .map_or(-1.0, |d| f64::from(d.base_epoch))
    }

    /// The document described as CDP `DOM.getDocument` with `depth` (negative for the whole
    /// tree) and `pierce`.
    #[wasm_bindgen(js_name = "getDocument", unchecked_return_type = "KsNodeInfo | null")]
    pub fn get_document(&self, depth: i32, pierce: bool) -> Result<JsValue, JsError> {
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(JsValue::NULL),
        };
        let doc_id = doc.root_node().id();
        let subtree = Subtree { depth, pierce };
        let mut node_handles = self.node_handles.borrow_mut();
        let cdp = describe_node(
            &doc,
            doc_id,
            &self.base_url,
            Some(subtree),
            &mut node_handles,
        );
        drop(node_handles);
        drop(doc);
        let node = cdp.ok_or_else(|| JsError::new("document node missing"))?;
        serde_wasm_bindgen::to_value(&node).map_err(|e| JsError::new(&e.to_string()))
    }

    /// `node_id` with its children to `depth` (negative for all), as CDP describes a node.
    #[wasm_bindgen(js_name = "nodeSubtree", unchecked_return_type = "KsNodeInfo | null")]
    pub fn node_subtree(&self, node_id: u32, depth: i32, pierce: bool) -> Result<JsValue, JsError> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Ok(JsValue::NULL);
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(JsValue::NULL),
        };
        if doc.get_node(internal_id).is_none() {
            drop(doc);
            return Ok(JsValue::NULL);
        }
        let subtree = Subtree { depth, pierce };
        let mut node_handles = self.node_handles.borrow_mut();
        let cdp = describe_node(
            &doc,
            internal_id,
            &self.base_url,
            Some(subtree),
            &mut node_handles,
        );
        drop(node_handles);
        drop(doc);
        match cdp {
            Some(node) => {
                serde_wasm_bindgen::to_value(&node).map_err(|e| JsError::new(&e.to_string()))
            }
            None => Ok(JsValue::NULL),
        }
    }

    #[wasm_bindgen(
        js_name = "documentBudgetError",
        unchecked_return_type = "KsSubtreeBudgetError | null"
    )]
    pub fn document_budget_error(&self, depth: i32, pierce: bool) -> Result<JsValue, JsError> {
        let doc = match self.doc.try_borrow() {
            Ok(doc) => doc,
            Err(_) => return Ok(JsValue::NULL),
        };
        let root = doc.root_node().id();
        drop(doc);
        budget_error_json(subtree_budget_error(self, root, Subtree { depth, pierce }))
    }

    #[wasm_bindgen(
        js_name = "nodeSubtreeBudgetError",
        unchecked_return_type = "KsSubtreeBudgetError | null"
    )]
    pub fn node_subtree_budget_error(
        &self,
        node_id: u32,
        depth: i32,
        pierce: bool,
    ) -> Result<JsValue, JsError> {
        let Some(root) = self.resolve_node_id(node_id) else {
            return Ok(JsValue::NULL);
        };
        budget_error_json(subtree_budget_error(self, root, Subtree { depth, pierce }))
    }

    /// The estimated serialized size past which one CDP reply is no longer safe to send.
    #[wasm_bindgen(js_name = "subtreeBudgetBytes")]
    pub fn subtree_budget_bytes(&self) -> f64 {
        SUBTREE_BUDGET_BYTES as f64
    }

    /// The estimated serialized size of one subtree. A caller that combines several reads into a
    /// single reply sums these, since the cap applies to the reply and not to each read.
    #[wasm_bindgen(js_name = "nodeSubtreeBytes")]
    pub fn node_subtree_bytes(&self, node_id: u32, depth: i32, pierce: bool) -> f64 {
        let Some(root) = self.resolve_node_id(node_id) else {
            return 0.0;
        };
        let Ok(doc) = self.doc.try_borrow() else {
            return 0.0;
        };
        let handles = self.node_handles.borrow();
        let size = subtree_size(
            &doc,
            root,
            &self.base_url,
            Subtree { depth, pierce },
            &handles,
        );
        drop(handles);
        drop(doc);
        size.at_least_bytes as f64
    }

    #[wasm_bindgen(
        js_name = "nodeDescriptionBudgetError",
        unchecked_return_type = "KsSubtreeBudgetError | null"
    )]
    pub fn node_description_budget_error(&self, node_id: u32) -> Result<JsValue, JsError> {
        let Some(root) = self.resolve_node_id(node_id) else {
            return Ok(JsValue::NULL);
        };
        budget_error_json(node_budget_error(self, root))
    }

    #[wasm_bindgen(js_name = "querySelector")]
    pub fn query_selector(&self, selector: &str) -> Result<i32, JsError> {
        self.query_selector_inner(selector)
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn query_selector_inner(&self, selector: &str) -> Result<i32, JsError> {
        self.flush_slot_assignments();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(-1),
        };
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| doc.query_selector(selector)));
        match result {
            Ok(Ok(Some(id))) => Ok(self.external_node_id_i32(id)),
            Ok(Ok(None)) => Ok(-1),
            Ok(Err(e)) => Err(JsError::new(&format!("{e:?}"))),
            Err(_) => Ok(-1),
        }
    }

    #[wasm_bindgen(js_name = "getElementById")]
    pub fn get_element_by_id(&self, id: &str) -> i32 {
        self.flush_slot_assignments();
        let Ok(doc) = self.doc.try_borrow() else {
            return -1;
        };
        match doc.get_element_by_id(id).and_then(|nid| doc.get_node(nid)) {
            Some(node) if node.attr(local_name!("id")) == Some(id) => {
                self.external_node_id_i32(node.id())
            }
            _ => -1,
        }
    }

    #[wasm_bindgen(js_name = "canonicalizeSelector")]
    pub fn canonicalize_selector(&self, selector: &str) -> Option<String> {
        let doc = self.doc.try_borrow().ok()?;
        panic::catch_unwind(panic::AssertUnwindSafe(|| {
            doc.try_parse_selector_list(selector).ok().map(|list| {
                use cssparser::ToCss as _;
                list.to_css_string()
            })
        }))
        .ok()
        .flatten()
    }

    #[wasm_bindgen(js_name = "canonicalizeSelectorNs")]
    pub fn canonicalize_selector_ns(
        &self,
        selector: &str,
        #[wasm_bindgen(unchecked_param_type = "Record<string, string>")] prefixes: JsValue,
    ) -> Option<String> {
        let map: std::collections::HashMap<String, String> =
            serde_wasm_bindgen::from_value(prefixes).ok()?;
        let default_ns = map.get("").cloned();
        let prefix_list: Vec<(String, String)> =
            map.into_iter().filter(|(k, _)| !k.is_empty()).collect();
        let doc = self.doc.try_borrow().ok()?;
        panic::catch_unwind(panic::AssertUnwindSafe(|| {
            doc.try_parse_selector_list_with_namespaces(
                selector,
                default_ns.as_deref(),
                &prefix_list,
            )
            .ok()
            .map(|list| {
                use cssparser::ToCss as _;
                list.to_css_string()
            })
        }))
        .ok()
        .flatten()
    }

    #[wasm_bindgen(js_name = "querySelectorAll")]
    pub fn query_selector_all(&self, selector: &str) -> Result<Vec<i32>, JsError> {
        self.query_selector_all_inner(selector)
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn query_selector_all_inner(&self, selector: &str) -> Result<Vec<i32>, JsError> {
        self.flush_slot_assignments();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(Vec::new()),
        };
        if let Some(tag) = simple_ascii_tag_selector(selector) {
            let ids = query_selector_all_by_tag(&doc, doc.root_node().id(), tag);
            return Ok(ids
                .into_iter()
                .map(|id| self.external_node_id_i32(id))
                .collect());
        }
        let result =
            panic::catch_unwind(panic::AssertUnwindSafe(|| doc.query_selector_all(selector)));
        match result {
            Ok(Ok(ids)) => Ok(ids
                .into_iter()
                .map(|id| self.external_node_id_i32(id))
                .collect()),
            Ok(Err(e)) => Err(JsError::new(&format!("{e:?}"))),
            Err(_) => Ok(Vec::new()),
        }
    }

    #[wasm_bindgen(js_name = "querySelectorAllInSubtree")]
    pub fn query_selector_all_in_subtree(
        &self,
        root_id: u32,
        selector: &str,
    ) -> Result<Vec<i32>, JsError> {
        self.flush_slot_assignments();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(Vec::new()),
        };
        let simple_tag = simple_ascii_tag_selector(selector);
        let selector_list = match simple_tag {
            Some(_) => None,
            None => Some(
                doc.try_parse_selector_list(selector)
                    .map_err(|e| JsError::new(&format!("{e:?}")))?,
            ),
        };
        let Some(root) = self
            .resolve_node_id(root_id)
            .filter(|id| doc.get_node(*id).is_some())
        else {
            return Ok(Vec::new());
        };
        let results = if let Some(tag) = simple_tag {
            query_selector_all_by_tag(&doc, root, tag)
        } else {
            let Some(selector_list) = selector_list.as_ref() else {
                return Ok(Vec::new());
            };
            let matched = panic::catch_unwind(panic::AssertUnwindSafe(|| {
                doc.query_selector_all_in_raw(root, selector_list)
            }));
            let Ok(results) = matched else {
                return Ok(Vec::new());
            };
            results.into_vec()
        };
        Ok(results
            .into_iter()
            .map(|id| self.external_node_id_i32(id))
            .collect())
    }

    #[wasm_bindgen(js_name = "matchesInSubtree")]
    pub fn matches_in_subtree(&self, node_id: u32, selector: &str) -> Result<bool, JsError> {
        self.matches_in_subtree_text(node_id, selector)
    }

    /// Byte-taking twin of `matchesInSubtree`. Selector text can come from a sheet the page
    /// cannot read, and wasm-bindgen marshals `&str` through `charCodeAt`/`encodeInto`, which
    /// page JS can replace. The caller encodes the text itself and passes the bytes instead.
    /// Invalid UTF-8 matches nothing.
    #[wasm_bindgen(js_name = "matchesInSubtreeBytes")]
    pub fn matches_in_subtree_bytes(&self, node_id: u32, selector: &[u8]) -> Result<bool, JsError> {
        match std::str::from_utf8(selector) {
            Ok(text) => self.matches_in_subtree_text(node_id, text),
            Err(_) => Ok(false),
        }
    }

    fn matches_in_subtree_text(&self, node_id: u32, selector: &str) -> Result<bool, JsError> {
        self.flush_slot_assignments();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(false),
        };
        let selector_list = doc
            .try_parse_selector_list(selector)
            .map_err(|e| JsError::new(&format!("{e:?}")))?;
        let Some(node) = self
            .resolve_node_id(node_id)
            .and_then(|id| doc.get_node(id))
        else {
            return Ok(false);
        };

        let m = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            node.matches_selector_raw(&selector_list)
        }));
        Ok(m.unwrap_or(false))
    }

    #[wasm_bindgen(js_name = "closestInTree")]
    pub fn closest_in_tree(&self, node_id: u32, selector: &str) -> Result<i32, JsError> {
        self.flush_slot_assignments();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(-1),
        };
        let selector_list = doc
            .try_parse_selector_list(selector)
            .map_err(|e| JsError::new(&format!("{e:?}")))?;
        let Some(node) = self
            .resolve_node_id(node_id)
            .and_then(|id| doc.get_node(id))
        else {
            return Ok(-1);
        };

        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| node.closest_raw(&selector_list)));
        match r {
            Ok(Some(matched)) => Ok(self.external_node_id_i32(matched)),
            _ => Ok(-1),
        }
    }

    #[wasm_bindgen(js_name = "outerHTML")]
    pub fn outer_html(&self, node_id: u32) -> String {
        self.outer_html_as(node_id, HtmlForm::Markup, self.scripting)
    }

    // For a node of a document with no browsing context, whose <noscript> holds real nodes
    // even in a scripted handle: its text is escaped like any other element's.
    #[wasm_bindgen(js_name = "outerHTMLWithoutScripting")]
    pub fn outer_html_without_scripting(&self, node_id: u32) -> String {
        self.outer_html_as(node_id, HtmlForm::Markup, false)
    }

    /// The node as markup that also carries live checkedness, for a caller that parses it
    /// into a new document; outerHTML is what the page and a CDP client see.
    #[wasm_bindgen(js_name = "snapshotHTML")]
    pub fn snapshot_html(&self, node_id: u32) -> String {
        self.outer_html_as(node_id, HtmlForm::Snapshot, self.scripting)
    }

    fn outer_html_as(&self, node_id: u32, form: HtmlForm, scripting: bool) -> String {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return String::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return String::new(),
        };
        let Some(n) = doc.get_node(internal_id) else {
            return String::new();
        };
        let templates = self.template_contents.borrow();
        let cx = HtmlContext {
            doc: &doc,
            form,
            scripting,
            templates: &templates,
            shadow_roots: None,
        };
        serialize_exact(cx, n, write_node_outer_html, write_node_outer_html, 0)
    }

    /// `outerHTML` as UTF-8 that JS reads in chunks, so the page never holds a whole copy.
    /// When `marker` is not empty, its first occurrence is removed; `doctype` (if not empty) is
    /// inserted there unless the rest already starts with a doctype after spaces and comments.
    #[wasm_bindgen(js_name = "outerHTMLBytes")]
    pub fn outer_html_bytes(&self, node_id: u32, marker: &str, doctype: &str) -> OuterHtmlBytes {
        OuterHtmlBytes::from_vec(self.outer_html_utf8(node_id, marker, doctype))
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn outer_html_utf8(&self, node_id: u32, marker: &str, doctype: &str) -> Vec<u8> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let Some(n) = doc.get_node(internal_id) else {
            return Vec::new();
        };
        let templates = self.template_contents.borrow();
        let cx = HtmlContext {
            doc: &doc,
            form: HtmlForm::Markup,
            scripting: self.scripting,
            templates: &templates,
            shadow_roots: None,
        };
        let mut out = serialize_exact(
            cx,
            n,
            write_node_outer_html,
            write_node_outer_html,
            doctype.len(),
        );
        drop(doc);
        if !marker.is_empty() {
            if let Some(at) = out.find(marker) {
                out.replace_range(at..at + marker.len(), "");
                if !doctype.is_empty() && !matches_leading_doctype(&out) {
                    out.insert_str(at, doctype);
                }
            }
        }
        out.into_bytes()
    }

    #[wasm_bindgen(js_name = "innerHTML")]
    pub fn inner_html(&self, node_id: u32) -> String {
        self.inner_html_as(node_id, self.scripting)
    }

    #[wasm_bindgen(js_name = "innerHTMLWithoutScripting")]
    pub fn inner_html_without_scripting(&self, node_id: u32) -> String {
        self.inner_html_as(node_id, false)
    }

    fn inner_html_as(&self, node_id: u32, scripting: bool) -> String {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return String::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return String::new(),
        };
        let Some(node) = doc.get_node(internal_id) else {
            return String::new();
        };
        let templates = self.template_contents.borrow();
        let cx = HtmlContext {
            doc: &doc,
            form: HtmlForm::Markup,
            scripting,
            templates: &templates,
            shadow_roots: None,
        };
        serialize_exact(cx, node, write_inner_html, write_inner_html, 0)
    }

    /// `getHTML()`: innerHTML that also writes the listed shadow roots as declarative templates.
    /// `roots` holds shadow root ids and `flags` their [`ShadowRootMarkup`] bits, index by index.
    /// `scriptless` serializes as `innerHTMLWithoutScripting` does.
    #[wasm_bindgen(js_name = "getHTML")]
    pub fn get_html(&self, node_id: u32, roots: &[u32], flags: &[u8], scriptless: bool) -> String {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return String::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return String::new(),
        };
        let Some(node) = doc.get_node(internal_id) else {
            return String::new();
        };
        let shadow_roots: ShadowRootsMarkup = roots
            .iter()
            .zip(flags)
            .filter_map(|(&root, &bits)| {
                Some((
                    self.resolve_node_id(root)?,
                    ShadowRootMarkup::from_bits(bits),
                ))
            })
            .collect();
        let templates = self.template_contents.borrow();
        let cx = HtmlContext {
            doc: &doc,
            form: HtmlForm::Markup,
            scripting: self.scripting && !scriptless,
            templates: &templates,
            shadow_roots: Some(&shadow_roots),
        };
        serialize_exact(cx, node, write_inner_html, write_inner_html, 0)
    }

    #[wasm_bindgen(js_name = "textContent")]
    pub fn text_content(&self, node_id: u32) -> String {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return String::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return String::new(),
        };
        match doc.get_node(internal_id) {
            Some(n) => n.text_content(),
            None => String::new(),
        }
    }

    #[wasm_bindgen(js_name = "nodeInfo", unchecked_return_type = "KsNodeInfo | null")]
    pub fn node_info(&self, node_id: u32) -> Result<JsValue, JsError> {
        let internal_id = self
            .resolve_node_id(node_id)
            .ok_or_else(|| JsError::new("node not found"))?;
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(JsValue::NULL),
        };
        let info = describe_node(
            &doc,
            internal_id,
            &self.base_url,
            None,
            &mut self.node_handles.borrow_mut(),
        )
        .ok_or_else(|| JsError::new("node not found"))?;
        serde_wasm_bindgen::to_value(&info).map_err(|e| JsError::new(&e.to_string()))
    }

    /// `nodeInfo`'s `attributes` and `attributeNamespaces` alone. The shim's attribute cache
    /// reads it, so an element wrapper never keeps a full `nodeInfo` record.
    #[wasm_bindgen(
        js_name = "attributeList",
        unchecked_return_type = "KsAttributeList | null"
    )]
    pub fn attribute_list(&self, node_id: u32) -> Result<JsValue, JsError> {
        match self.read_attribute_list(node_id) {
            NodeRead::Missing => Err(JsError::new("node not found")),
            NodeRead::Busy => Ok(JsValue::NULL),
            NodeRead::Read(list) => {
                serde_wasm_bindgen::to_value(&list).map_err(|e| JsError::new(&e.to_string()))
            }
        }
    }

    pub(crate) fn read_attribute_list(&self, node_id: u32) -> NodeRead<AttributeList> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return NodeRead::Missing;
        };
        let Ok(doc) = self.doc.try_borrow() else {
            return NodeRead::Busy;
        };
        let list = doc.get_node(internal_id).map(describe_attributes);
        drop(doc);
        match list {
            Some(list) => NodeRead::Read(list),
            None => NodeRead::Missing,
        }
    }

    /// The first non-empty value of an attribute whose qualified name is `id`, as found in
    /// `nodeInfo`'s attribute list. Named-global stamping reads it for every `[id]` element and
    /// every insertion, where building the full `nodeInfo` record dominated allocation.
    #[wasm_bindgen(js_name = "idAttribute")]
    pub fn id_attribute(&self, node_id: u32) -> Option<String> {
        let internal_id = self.resolve_node_id(node_id)?;
        let doc = self.doc.try_borrow().ok()?;
        let value = match &doc.get_node(internal_id)?.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                unprefixed_id(data).map(str::to_owned)
            }
            _ => None,
        };
        drop(doc);
        value
    }

    /// Single preorder light-DOM pass collecting the buckets needed during document startup
    /// (`namedIds`, declarative shadow templates, `<svg><use>`, preload links, iframes, scripts).
    #[wasm_bindgen(js_name = "startupScan", unchecked_return_type = "KsStartupScan")]
    pub fn startup_scan(&self) -> Result<JsValue, JsError> {
        let scan = self.collect_startup_scan();
        serde_wasm_bindgen::to_value(&scan).map_err(|e| JsError::new(&e.to_string()))
    }

    pub(crate) fn collect_startup_scan(&self) -> StartupScanResult {
        self.flush_slot_assignments();
        let mut out = StartupScanResult::default();
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return out,
        };
        let mut handles = self.node_handles.borrow_mut();
        let mut seen_ids: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();
        let mut stack: Vec<(NodeId, bool, bool)> = doc
            .root_node()
            .children()
            .into_iter()
            .rev()
            .map(|id| (id, false, false))
            .collect();
        while let Some((id, in_svg, in_template)) = stack.pop() {
            let Some(node) = doc.get_node(id) else {
                continue;
            };
            let mut child_in_svg = in_svg;
            let mut child_in_template = in_template;
            if let Some(data) = node.element_data() {
                let state = scan_startup_element(
                    data,
                    id,
                    in_svg,
                    in_template,
                    &mut handles,
                    &mut seen_ids,
                    &mut out,
                );
                child_in_svg = state.0;
                child_in_template = state.1;
            }
            // Most nodes are leaves, so skip building the child iterator for them.
            let children = node.children();
            if !children.is_empty() {
                stack.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|child| (child, child_in_svg, child_in_template)),
                );
            }
        }
        drop(handles);
        drop(doc);
        out
    }

    // Wrapper creation does not need CDP ids, child counts or attribute snapshots.
    #[wasm_bindgen(
        js_name = "nodeIdentity",
        unchecked_return_type = "KsNodeIdentity | null"
    )]
    pub fn node_identity(&self, node_id: u32) -> Result<JsValue, JsError> {
        let internal_id = self
            .resolve_node_id(node_id)
            .ok_or_else(|| JsError::new("node not found"))?;
        let doc = match self.doc.try_borrow() {
            Ok(doc) => doc,
            Err(_) => return Ok(JsValue::NULL),
        };
        let info = doc.get_node(internal_id).map(describe_node_identity);
        drop(doc);
        let info = info.ok_or_else(|| JsError::new("node not found"))?;
        serde_wasm_bindgen::to_value(&info).map_err(|e| JsError::new(&e.to_string()))
    }

    /// An element's namespace (`""` for none), prefix (`""` for none) and local name, which
    /// `nodeInfo` folds into one name and omits the HTML and null namespaces from.
    #[wasm_bindgen(js_name = "elementName")]
    pub fn element_name(&self, node_id: u32) -> Option<Vec<String>> {
        let internal_id = self.resolve_node_id(node_id)?;
        let doc = self.doc.try_borrow().ok()?;
        let name = match &doc.get_node(internal_id)?.data {
            NodeData::Element(data) => vec![
                data.namespace().to_string(),
                data.prefix().map_or_else(String::new, |p| p.to_string()),
                data.name.local.to_string(),
            ],
            _ => return None,
        };
        drop(doc);
        Some(name)
    }

    #[wasm_bindgen(js_name = "childIds")]
    pub fn child_ids(&self, node_id: u32) -> Vec<u32> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        match doc.get_node(internal_id) {
            Some(n) => n
                .children()
                .iter()
                .map(|id| self.external_node_id(id))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The number of children of `node_id`, or 0 for an unknown node.
    #[wasm_bindgen(js_name = "childCount")]
    pub fn child_count(&self, node_id: u32) -> u32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return 0;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return 0,
        };
        let count = doc.get_node(internal_id).map_or(0, |n| n.children().len());
        drop(doc);
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// The child of `node_id` at `index`, or -1 past the end. Edge and append reads use it so a
    /// large parent is not copied out through `childIds` on every mutation.
    #[wasm_bindgen(js_name = "childIdAt")]
    pub fn child_id_at(&self, node_id: u32, index: u32) -> i32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return -1;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return -1,
        };
        let child = doc
            .get_node(internal_id)
            .and_then(|n| n.children().get(index as usize));
        drop(doc);
        child.map_or(-1, |id| self.external_node_id_i32(id))
    }

    /// The first element child of `node_id`, or -1 when there is none.
    #[wasm_bindgen(js_name = "firstElementChildId")]
    pub fn first_element_child_id(&self, node_id: u32) -> i32 {
        self.edge_element_child_id(node_id, false)
    }

    /// The last element child of `node_id`, or -1 when there is none.
    #[wasm_bindgen(js_name = "lastElementChildId")]
    pub fn last_element_child_id(&self, node_id: u32) -> i32 {
        self.edge_element_child_id(node_id, true)
    }

    fn edge_element_child_id(&self, node_id: u32, from_end: bool) -> i32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return -1;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return -1,
        };
        let found = doc.get_node(internal_id).and_then(|n| {
            let kids = n.children();
            if from_end {
                kids.iter()
                    .rev()
                    .find(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
            } else {
                kids.iter()
                    .find(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
            }
        });
        drop(doc);
        found.map_or(-1, |id| self.external_node_id_i32(id))
    }

    /// The number of element children of `node_id`, or 0 for an unknown node.
    #[wasm_bindgen(js_name = "childElementCount")]
    pub fn child_element_count(&self, node_id: u32) -> u32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return 0;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return 0,
        };
        let count = doc.get_node(internal_id).map_or(0, |n| {
            n.children()
                .iter()
                .filter(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
                .count()
        });
        drop(doc);
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// External ids of the element children of `node_id` in tree order.
    #[wasm_bindgen(js_name = "elementChildIds")]
    pub fn element_child_ids(&self, node_id: u32) -> Vec<u32> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let ids = match doc.get_node(internal_id) {
            Some(n) => n
                .children()
                .iter()
                .filter(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
                .map(|cid| self.external_node_id(cid))
                .collect(),
            None => Vec::new(),
        };
        drop(doc);
        ids
    }

    /// The next (`forward = true`) or previous (`forward = false`) element sibling of `node_id`,
    /// or -1 when there is none.
    #[wasm_bindgen(js_name = "adjacentElementSiblingId")]
    pub fn adjacent_element_sibling_id(&self, node_id: u32, forward: bool) -> i32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return -1;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return -1,
        };
        let found = doc
            .get_node(internal_id)
            .and_then(|n| n.parent_id())
            .and_then(|pid| doc.get_node(pid))
            .and_then(|parent| {
                let kids = parent.children();
                if forward {
                    let mut iter = kids.iter();
                    iter.position(|id| id == internal_id)?;
                    iter.find(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
                } else {
                    let mut iter = kids.iter().rev();
                    iter.position(|id| id == internal_id)?;
                    iter.find(|&cid| doc.get_node(cid).is_some_and(is_dom_element))
                }
            });
        drop(doc);
        found.map_or(-1, |id| self.external_node_id_i32(id))
    }

    #[wasm_bindgen(js_name = "parentId")]
    pub fn parent_id(&self, node_id: u32) -> i32 {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return -1;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return -1,
        };
        match doc.get_node(internal_id).and_then(|n| n.parent_id()) {
            Some(p) => self.external_node_id_i32(p),
            None => -1,
        }
    }

    #[wasm_bindgen(js_name = "isInclusiveAncestor")]
    pub fn is_inclusive_ancestor(&self, ancestor_id: u32, node_id: u32) -> bool {
        let (Some(ancestor), Some(mut cur)) = (
            self.resolve_node_id(ancestor_id),
            self.resolve_node_id(node_id),
        ) else {
            return false;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return false,
        };
        if doc.get_node(ancestor).is_none() {
            return false;
        }
        for _ in 0..4096 {
            if cur == ancestor {
                return true;
            }
            match doc.get_node(cur).and_then(|n| n.parent_id()) {
                Some(p) if p != cur => cur = p,
                _ => return false,
            }
        }
        false
    }

    #[wasm_bindgen(js_name = "descendantsOf")]
    pub fn descendants_of(&self, node_id: u32) -> Vec<u32> {
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        collect_descendants(
            &doc,
            internal_id,
            &mut out,
            &mut self.node_handles.borrow_mut(),
        );
        out
    }

    /// HTML elements under `root_id` named `local_name` (any hyphenated name when empty), in the
    /// shadow-including tree order that custom element upgrades follow; templates hold none.
    #[wasm_bindgen(js_name = "customElementCandidates")]
    pub fn custom_element_candidates(
        &self,
        root_id: u32,
        include_root: bool,
        local_name: &str,
    ) -> Vec<u32> {
        let Some(root) = self.resolve_node_id(root_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Vec::new(),
        };
        let mut handles = self.node_handles.borrow_mut();
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let Some(node) = doc.get_node(id) else {
                continue;
            };
            if let Some(data) = node.element_data().filter(|d| *d.namespace() == ns!(html)) {
                let local = &*data.name.local;
                let matches = if local_name.is_empty() {
                    local.contains('-')
                } else {
                    local == local_name
                };
                if matches && (include_root || id != root) {
                    out.push(handles.external_for(id));
                }
                if data.name.local == local_name!("template") {
                    continue;
                }
            }
            stack.extend(node.children().into_iter().rev());
            stack.extend(node.attached_shadow_root_id());
        }
        drop(handles);
        drop(doc);
        out
    }

    /// Pairs of resource node ID and kind, in shadow-including tree order.
    #[wasm_bindgen(js_name = "insertedResourceDescendants")]
    pub fn inserted_resource_descendants(&self, root_id: u32) -> Vec<u32> {
        const MAX_DEPTH: usize = 100_000;
        let Some(root) = self.resolve_node_id(root_id) else {
            return Vec::new();
        };
        let doc = match self.doc.try_borrow() {
            Ok(doc) => doc,
            Err(_) => return Vec::new(),
        };
        let mut ancestor = root;
        let mut connected = false;
        for _ in 0..MAX_DEPTH {
            if ancestor == doc.root_node().id() {
                connected = true;
                break;
            }
            let Some(node) = doc.get_node(ancestor) else {
                break;
            };
            match node
                .parent_id()
                .or_else(|| node.shadow_root_data().map(|data| data.host))
            {
                Some(parent) if parent != ancestor => ancestor = parent,
                _ => break,
            }
        }
        if !connected {
            return Vec::new();
        }
        let mut handles = self.node_handles.borrow_mut();
        let mut out = Vec::new();
        let mut stack = vec![(root, 0)];
        while let Some((id, depth)) = stack.pop() {
            let Some(node) = doc.get_node(id) else {
                continue;
            };
            if let Some(data) = node
                .element_data()
                .filter(|data| *data.namespace() == ns!(html))
            {
                let local = &*data.name.local;
                let kind = match local {
                    "iframe" => 0,
                    "script" => 1,
                    "link" => 2,
                    "track" => 3,
                    _ => 4,
                };
                if id != root && kind != 4 {
                    out.extend([handles.external_for(id), kind]);
                }
                if local == "template" {
                    continue;
                }
            }
            if depth < MAX_DEPTH {
                stack.extend(
                    node.children()
                        .into_iter()
                        .rev()
                        .map(|child| (child, depth + 1)),
                );
                stack.extend(
                    node.attached_shadow_root_id()
                        .map(|child| (child, depth + 1)),
                );
            }
        }
        drop(handles);
        drop(doc);
        out
    }

    #[wasm_bindgen(js_name = "innerTextRendered", unchecked_return_type = "string | null")]
    pub fn inner_text_rendered(&self, node_id: u32) -> JsValue {
        if self.layout_mode.get() == LayoutMode::Off {
            return JsValue::NULL;
        }
        self.ensure_layout();
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return JsValue::NULL;
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return JsValue::NULL,
        };
        let res = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            crate::dom::inner_text::inner_text(&doc, internal_id)
        }))
        .unwrap_or(None);
        drop(doc);
        match res {
            Some(s) => JsValue::from_str(&s),
            None => JsValue::NULL,
        }
    }

    #[wasm_bindgen(js_name = "serialize")]
    pub fn serialize(&self) -> Result<Vec<u8>, JsError> {
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return Ok(Vec::new()),
        };
        Ok(doc.root_node().outer_html().into_bytes())
    }

    #[wasm_bindgen(js_name = "fromSerialized")]
    pub fn from_serialized(bytes: &[u8], base_url: &str) -> Result<DomHandle, JsError> {
        let html = std::str::from_utf8(bytes)
            .map_err(|e| JsError::new(&format!("serialized DOM is not UTF-8: {e}")))?;
        Ok(DomHandle::new(html, base_url))
    }
}

fn scan_startup_element<'a>(
    data: &'a ElementData,
    id: NodeId,
    in_svg: bool,
    in_template: bool,
    handles: &mut NodeHandleMap,
    seen_ids: &mut rustc_hash::FxHashSet<&'a str>,
    out: &mut StartupScanResult,
) -> (bool, bool) {
    if !in_template && !data.attrs.is_empty() {
        record_named_id(data, seen_ids, out);
    }
    let local = &data.name.local;
    if *local == local_name!("template") {
        if has_unprefixed_attr(data, &local_name!("shadowrootmode")) {
            out.shadow_templates.push(handles.external_for(id));
        }
        // Template contents stay inert for document buckets, but declarative
        // shadow roots nested inside them still attach.
        return (in_svg, true);
    }
    if in_template {
        return (in_svg, true);
    }
    let mut child_in_svg = in_svg;
    if *local == local_name!("svg") {
        child_in_svg = true;
    } else if in_svg && *local == local_name!("use") {
        out.svg_uses.push(handles.external_for(id));
    } else if *local == local_name!("link") {
        if has_preload_rel(data) {
            out.preload_links.push(handles.external_for(id));
        }
    } else if *local == local_name!("iframe") {
        out.iframes.push(handles.external_for(id));
    } else if *local == local_name!("script") {
        out.scripts.push(handles.external_for(id));
    }
    (child_in_svg, false)
}

#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StartupScanResult {
    pub(crate) named_ids: String,
    pub(crate) shadow_templates: Vec<u32>,
    pub(crate) svg_uses: Vec<u32>,
    pub(crate) preload_links: Vec<u32>,
    pub(crate) iframes: Vec<u32>,
    pub(crate) scripts: Vec<u32>,
}

fn unprefixed_id(data: &ElementData) -> Option<&str> {
    data.attrs
        .iter()
        .find(|a| a.prefix().is_none() && a.name.local == local_name!("id") && !a.value.is_empty())
        .map(|a| a.value.as_str())
}

fn has_unprefixed_attr(data: &ElementData, local: &LocalName) -> bool {
    data.attrs
        .iter()
        .any(|a| a.prefix().is_none() && a.name.local == *local)
}

fn has_preload_rel(data: &ElementData) -> bool {
    data.attrs.iter().any(|a| {
        a.prefix().is_none()
            && a.name.local == local_name!("rel")
            && a.value
                .split_ascii_whitespace()
                .any(|t| t.eq_ignore_ascii_case("preload"))
    })
}

// Every non-empty id is a named property, not only valid JS identifiers.
fn record_named_id<'a>(
    data: &'a ElementData,
    seen: &mut rustc_hash::FxHashSet<&'a str>,
    out: &mut StartupScanResult,
) {
    let Some(id_val) = unprefixed_id(data) else {
        return;
    };
    if !seen.insert(id_val) {
        return;
    }
    if !out.named_ids.is_empty() {
        out.named_ids.push('\0');
    }
    out.named_ids.push_str(id_val);
}
