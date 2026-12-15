// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! The document an XMLHttpRequest XML response parses into. The response's bytes are decoded,
//! parsed by roxmltree, which rejects markup that is not well-formed, and its tree is copied into
//! a Blitz document with each name's namespace and prefix, so the page never holds the body.

use std::borrow::Cow;
use std::sync::Arc;

use blitz_dom::node::Attribute;
use blitz_dom::{BaseDocument, DocumentConfig, LocalName, Namespace, NodeId, Prefix, QualName};
use blitz_html::{HtmlDocument, HtmlProvider};
use encoding_rs::{Encoding, UTF_8};
use usvg::roxmltree;
use wasm_bindgen::prelude::*;

use crate::dom::xml::{XMLNS_NS, XML_NS};
use crate::DomHandle;

/// A well-formed XML response: its document, the encoding the body was decoded with and the
/// document's leading doctype.
#[wasm_bindgen]
pub struct XmlDocument {
    handle: DomHandle,
    encoding: &'static Encoding,
    doctype: Option<Doctype>,
    exact_names: bool,
}

// wasm-bindgen requires this marker for `into_handle`, which takes the result by value. The
// only field that is not unwind-safe is the DomHandle, whose marker in lib.rs gives the reason.
impl std::panic::UnwindSafe for XmlDocument {}

#[derive(Debug, PartialEq)]
pub(crate) struct Doctype {
    pub name: String,
    pub public_id: String,
    pub system_id: String,
    /// Whether it names an external subset (`SYSTEM` or `PUBLIC`), even with an empty literal.
    pub external: bool,
}

#[wasm_bindgen]
impl XmlDocument {
    /// Decodes and checks the body, then parses it into a document at `base_url`. `charset` is
    /// the final MIME type's. Without a document (an encoding the body does not decode in, or
    /// markup that is not well-formed), this returns `undefined`, as the XHR document response
    /// returns null.
    pub fn parse(bytes: &[u8], charset: Option<String>, base_url: &str) -> Option<XmlDocument> {
        let (encoding, text) = decode(bytes, charset.as_deref())?;
        let doctype = leading_doctype(&text);
        let (handle, exact_names) = match parse_tree(&text, doctype.as_ref())? {
            Parsed::Tree(tree) => {
                let handle =
                    DomHandle::build_with(text.len(), base_url, false, 1280, 720, |config| {
                        build_document(&tree, config)
                    });
                (handle, true)
            }
            Parsed::Unchecked => (DomHandle::new(&text, base_url), false),
        };
        Some(XmlDocument {
            handle,
            encoding,
            doctype,
            exact_names,
        })
    }

    /// Whether the document's elements and attributes carry the namespaces and prefixes the
    /// markup gives them. A document roxmltree could not finish comes from the forgiving parser.
    #[wasm_bindgen(getter, js_name = "exactNames")]
    pub fn exact_names(&self) -> bool {
        self.exact_names
    }

    /// The name of the encoding the body was decoded with.
    #[wasm_bindgen(getter)]
    pub fn encoding(&self) -> &str {
        self.encoding.name()
    }

    #[wasm_bindgen(getter, js_name = "doctypeName")]
    pub fn doctype_name(&self) -> Option<String> {
        self.doctype.as_ref().map(|d| d.name.clone())
    }

    #[wasm_bindgen(getter, js_name = "doctypePublicId")]
    pub fn doctype_public_id(&self) -> &str {
        self.doctype.as_ref().map_or("", |d| &d.public_id)
    }

    #[wasm_bindgen(getter, js_name = "doctypeSystemId")]
    pub fn doctype_system_id(&self) -> &str {
        self.doctype.as_ref().map_or("", |d| &d.system_id)
    }

    /// The document, consuming this result.
    #[wasm_bindgen(js_name = "intoHandle")]
    pub fn into_handle(self) -> DomHandle {
        self.handle
    }
}

/// Decodes the body in its byte order mark's encoding, else `charset`'s, else its XML
/// declaration's, else UTF-8. `None` when the declaration names an encoding that is not
/// supported or the bytes do not decode: XML treats an encoding error as fatal.
pub(crate) fn decode<'a>(
    bytes: &'a [u8],
    charset: Option<&str>,
) -> Option<(&'static Encoding, Cow<'a, str>)> {
    let (encoding, body) = match Encoding::for_bom(bytes) {
        Some((encoding, bom)) => (encoding, &bytes[bom..]),
        None => match charset.and_then(|c| Encoding::for_label(c.trim().as_bytes())) {
            Some(encoding) => (encoding, bytes),
            None => (declared_encoding(bytes)?, bytes),
        },
    };
    let text = if encoding == UTF_8 {
        // UTF-8 borrows the bytes, so the body is not copied.
        Cow::Borrowed(std::str::from_utf8(body).ok()?)
    } else {
        encoding.decode_without_bom_handling_and_without_replacement(body)?
    };
    Some((encoding, text))
}

/// The encoding the XML declaration names, UTF-8 when there is no declaration or it names none,
/// and `None` when it names one that is not supported. A UTF-16 label read as ASCII means UTF-8.
fn declared_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    let Some(label) = xml_declaration(bytes).and_then(|decl| pseudo_attribute(decl, b"encoding"))
    else {
        return Some(UTF_8);
    };
    Encoding::for_label(label).map(Encoding::output_encoding)
}

/// The XML declaration's contents between `<?xml` and `?>`, if the text starts with one.
fn xml_declaration(bytes: &[u8]) -> Option<&[u8]> {
    let rest = bytes.strip_prefix(b"<?xml")?;
    if !rest.first().copied().is_some_and(is_xml_space) {
        return None;
    }
    // A declaration is short; the bound keeps a body without `?>` from being searched whole.
    let head = &rest[..rest.len().min(1024)];
    let end = head.windows(2).position(|w| w == b"?>")?;
    Some(&head[..end])
}

/// The value of the pseudo-attribute `name` in an XML declaration.
fn pseudo_attribute<'a>(decl: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let at = decl.windows(name.len()).position(|w| w == name)?;
    let rest = trim_xml_space(&decl[at + name.len()..]).strip_prefix(b"=")?;
    let (&quote, rest) = trim_xml_space(rest).split_first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let end = rest.iter().position(|&b| b == quote)?;
    Some(&rest[..end])
}

pub(crate) enum Parsed<'input> {
    Tree(roxmltree::Document<'input>),
    /// Well-formed as far as roxmltree read, which stopped at an entity it cannot resolve.
    Unchecked,
}

/// `text` as an XML document, or `None` when it is not well-formed. An undeclared entity is no
/// error when the doctype names an external subset, which Kitesurf never reads, unless the
/// document is standalone (XML 1.0, WFC: Entity Declared); roxmltree stops there, so the rest
/// goes unchecked and the forgiving parser builds the document.
pub(crate) fn parse_tree<'input>(
    text: &'input str,
    doctype: Option<&Doctype>,
) -> Option<Parsed<'input>> {
    if nesting_bound(text) > MAX_NESTING {
        return None;
    }
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    match roxmltree::Document::parse_with_options(text, options) {
        Ok(tree) => Some(Parsed::Tree(tree)),
        Err(roxmltree::Error::UnknownEntityReference(..))
            if doctype.is_some_and(|d| d.external) && !is_standalone(text) =>
        {
            Some(Parsed::Unchecked)
        }
        Err(_) => None,
    }
}

/// The deepest nesting parsed; deeper markup gives no document, as Chrome's parser does past
/// 5000 levels. roxmltree recurses once per level, and a page isolate's stack ran out between
/// 1536 and 1792 levels, so this keeps room for the JS frames below the call.
pub(crate) const MAX_NESTING: usize = 512;

/// The entity expansions roxmltree nests before it reports a reference loop.
pub(crate) const ENTITY_DEPTH_LIMIT: usize = 10;

/// An upper bound on how deep roxmltree nests for `text`: the open elements in the body, plus
/// the deepest literal of the internal subset once per entity expansion, since an entity's
/// replacement text nests where it is referenced, and itself or another entity in it.
pub(crate) fn nesting_bound(text: &str) -> usize {
    let (deepest, literal_depth) = markup_depth(text.as_bytes());
    deepest + ENTITY_DEPTH_LIMIT * literal_depth
}

/// The deepest element nesting in `bytes`, and the deepest in any quoted literal of a `<!…>`
/// declaration among them. Comments, CDATA and processing instructions are skipped.
fn markup_depth(bytes: &[u8]) -> (usize, usize) {
    let skip_past = |from: usize, end: &[u8]| {
        bytes[from..]
            .windows(end.len())
            .position(|w| w == end)
            .map_or(bytes.len(), |at| from + at + end.len())
    };
    let (mut depth, mut deepest, mut literal_depth) = (0usize, 0usize, 0usize);
    let mut i = 0;
    while let Some(at) = bytes[i..].iter().position(|&b| b == b'<') {
        i += at;
        let rest = &bytes[i..];
        if rest.starts_with(b"<!--") {
            i = skip_past(i + 4, b"-->");
        } else if rest.starts_with(b"<![CDATA[") {
            i = skip_past(i + 9, b"]]>");
        } else if rest.starts_with(b"<?") {
            i = skip_past(i + 2, b"?>");
        } else if rest.starts_with(b"<!") {
            let (end, deepest_literal) = doctype_extent(bytes, i);
            literal_depth = literal_depth.max(deepest_literal);
            i = end;
        } else if rest.starts_with(b"</") {
            depth = depth.saturating_sub(1);
            i = skip_past(i + 2, b">");
        } else {
            let (end, self_closing) = start_tag_extent(bytes, i);
            if !self_closing {
                depth += 1;
                deepest = deepest.max(depth);
            }
            i = end;
        }
    }
    (deepest, literal_depth)
}

/// The end of the start tag at `start`, past its `>`, and whether it closes itself. Quoted
/// attribute values may hold `>` and `/`.
fn start_tag_extent(bytes: &[u8], start: usize) -> (usize, bool) {
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate().skip(start + 1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return (i + 1, bytes[i - 1] == b'/'),
            None => {}
        }
    }
    (bytes.len(), false)
}

/// The end of the `<!…>` declaration at `start`, past its `>`, and the deepest element nesting
/// in its quoted literals. Comments and processing instructions in an internal subset are
/// skipped, so a quote in them does not open a literal.
fn doctype_extent(bytes: &[u8], start: usize) -> (usize, usize) {
    let (mut quote, mut brackets, mut deepest) = (None, 0usize, 0usize);
    let mut literal_start = 0;
    let mut i = start + 2;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => {
                quote = None;
                deepest = deepest.max(markup_depth(&bytes[literal_start..i]).0);
            }
            Some(_) => {}
            None if bytes[i..].starts_with(b"<!--") || bytes[i..].starts_with(b"<?") => {
                let end: &[u8] = if bytes[i + 1] == b'!' { b"-->" } else { b"?>" };
                i = bytes[i + 2..]
                    .windows(end.len())
                    .position(|w| w == end)
                    .map_or(bytes.len(), |at| i + 2 + at + end.len());
                continue;
            }
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                literal_start = i + 1;
            }
            None if b == b'[' => brackets += 1,
            None if b == b']' => brackets = brackets.saturating_sub(1),
            None if b == b'>' && brackets == 0 => return (i + 1, deepest),
            None => {}
        }
        i += 1;
    }
    (bytes.len(), deepest)
}

/// Copies roxmltree's tree into a new document. Processing instructions are dropped: Blitz
/// has no node for them. Text outside the root element is only whitespace, which XML drops.
fn build_document(tree: &roxmltree::Document, mut config: DocumentConfig) -> HtmlDocument {
    // Markup set later through innerHTML still parses as HTML, as in a DOMParser XML document.
    config.html_parser_provider = Some(Arc::new(HtmlProvider));
    let mut doc = BaseDocument::new(config);
    let mut mutr = doc.mutate();
    let document_id = mutr.doc.root_node().id();
    let source = tree.input_text();
    // An explicit stack, so a deeply nested document cannot overflow the wasm stack.
    let mut pending: Vec<(roxmltree::Node, NodeId)> = tree
        .root()
        .children()
        .rev()
        .map(|child| (child, document_id))
        .collect();
    while let Some((node, parent_id)) = pending.pop() {
        let id = match node.node_type() {
            roxmltree::NodeType::Element => {
                let name = element_name(source, &node);
                mutr.create_element(name, element_attributes(source, &node))
            }
            roxmltree::NodeType::Text if parent_id != document_id => {
                mutr.create_text_node(node.text().unwrap_or_default())
            }
            roxmltree::NodeType::Comment => {
                mutr.create_comment_node(node.text().unwrap_or_default())
            }
            _ => continue,
        };
        mutr.append_children(parent_id, &[id]);
        pending.extend(node.children().rev().map(|child| (child, id)));
    }
    drop(mutr);
    HtmlDocument::from(doc)
}

fn namespace(uri: Option<&str>) -> Namespace {
    uri.map(Namespace::from).unwrap_or_default()
}

/// The prefix of the qualified name in `source` at `at`, checked against the parsed local name.
/// `None` when the name has no prefix or `at` does not point at it, as for an element that an
/// entity's replacement text declared.
fn source_prefix<'a>(source: &'a str, at: usize, local: &str) -> Option<Option<&'a str>> {
    let rest = source.get(at..)?;
    let end = rest
        .find(|c: char| is_xml_space_char(c) || matches!(c, '/' | '>' | '='))
        .unwrap_or(rest.len());
    match rest[..end].split_once(':') {
        Some((prefix, name)) if name == local => Some(Some(prefix)),
        None if &rest[..end] == local => Some(None),
        _ => None,
    }
}

fn element_name(source: &str, node: &roxmltree::Node) -> QualName {
    let tag = node.tag_name();
    let prefix = source_prefix(source, node.range().start + 1, tag.name()).unwrap_or_else(|| {
        tag.namespace()
            .and_then(|uri| node.lookup_prefix(uri))
            .filter(|p| !p.is_empty())
    });
    QualName::new(
        prefix.map(Prefix::from),
        namespace(tag.namespace()),
        LocalName::from(tag.name()),
    )
}

/// The element's attributes in source order, with its namespace declarations, which roxmltree
/// keeps apart from them.
fn element_attributes(source: &str, node: &roxmltree::Node) -> Vec<Attribute> {
    let mut attributes: Vec<(usize, Attribute)> = node
        .attributes()
        .map(|attr| {
            let at = attr.range_qname().start;
            let prefix = source_prefix(source, at, attr.name()).unwrap_or_else(|| {
                attr.namespace()
                    .and_then(|uri| node.lookup_prefix(uri))
                    .filter(|p| !p.is_empty())
            });
            let name = QualName::new(
                prefix.map(Prefix::from),
                namespace(attr.namespace()),
                LocalName::from(attr.name()),
            );
            (at, Attribute::new(name, attr.value()))
        })
        .collect();
    for (at, prefix) in namespace_declarations(source, node.range().start) {
        // roxmltree binds no element to the `xml` prefix, so its lookup finds nothing.
        let value = match prefix {
            Some("xml") => XML_NS,
            _ => node.lookup_namespace_uri(prefix).unwrap_or_default(),
        };
        let name = match prefix {
            Some(prefix) => QualName::new(
                Some(Prefix::from("xmlns")),
                Namespace::from(XMLNS_NS),
                LocalName::from(prefix),
            ),
            None => QualName::new(None, Namespace::from(XMLNS_NS), LocalName::from("xmlns")),
        };
        attributes.push((at, Attribute::new(name, value)));
    }
    attributes.sort_by_key(|(at, _)| *at);
    attributes.into_iter().map(|(_, attr)| attr).collect()
}

/// The namespace declarations in the start tag at `start`, with their offsets: `None` for
/// `xmlns`, the prefix for `xmlns:prefix`. The tag is well-formed, so quotes always close.
fn namespace_declarations(source: &str, start: usize) -> Vec<(usize, Option<&str>)> {
    let mut found = Vec::new();
    let Some(tag) = source.get(start..).and_then(|s| s.strip_prefix('<')) else {
        return found;
    };
    let bytes = tag.as_bytes();
    let mut i = bytes
        .iter()
        .position(|&b| is_xml_space(b) || b == b'/' || b == b'>')
        .unwrap_or(bytes.len());
    loop {
        while i < bytes.len() && is_xml_space(bytes[i]) {
            i += 1;
        }
        if i >= bytes.len() || matches!(bytes[i], b'/' | b'>') {
            return found;
        }
        let name_start = i;
        while i < bytes.len() && !is_xml_space(bytes[i]) && bytes[i] != b'=' {
            i += 1;
        }
        let name = &tag[name_start..i];
        if name == "xmlns" {
            found.push((start + 1 + name_start, None));
        } else if let Some(prefix) = name.strip_prefix("xmlns:") {
            found.push((start + 1 + name_start, Some(prefix)));
        }
        let Some(quote_at) = bytes[i..].iter().position(|&b| b == b'"' || b == b'\'') else {
            return found;
        };
        let quote = bytes[i + quote_at];
        let value_start = i + quote_at + 1;
        let Some(len) = bytes[value_start..].iter().position(|&b| b == quote) else {
            return found;
        };
        i = value_start + len + 1;
    }
}

fn is_standalone(text: &str) -> bool {
    xml_declaration(text.as_bytes())
        .and_then(|decl| pseudo_attribute(decl, b"standalone"))
        .is_some_and(|value| value == b"yes")
}

/// The doctype before the root element, after whitespace, comments and processing instructions.
/// The scan reads markup well-formed or not; a document that is not well-formed is dropped later.
pub(crate) fn leading_doctype(text: &str) -> Option<Doctype> {
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(is_xml_space_char);
        if rest.starts_with("<?") {
            rest = &rest[rest[2..].find("?>")? + 4..];
        } else if rest.starts_with("<!--") {
            rest = &rest[rest[4..].find("-->")? + 7..];
        } else {
            break;
        }
    }
    let rest = rest.strip_prefix("<!DOCTYPE")?;
    if !rest.starts_with(is_xml_space_char) {
        return None;
    }
    let rest = rest.trim_start_matches(is_xml_space_char);
    let name_end = rest
        .find(|c: char| is_xml_space_char(c) || c == '[' || c == '>')
        .unwrap_or(rest.len());
    let (name, rest) = rest.split_at(name_end);
    let rest = rest.trim_start_matches(is_xml_space_char);
    let mut doctype = Doctype {
        name: name.to_string(),
        public_id: String::new(),
        system_id: String::new(),
        external: false,
    };
    if let Some(rest) = rest.strip_prefix("PUBLIC") {
        doctype.external = true;
        let (public_id, rest) = quoted_literal(rest)?;
        doctype.public_id = public_id.to_string();
        doctype.system_id = quoted_literal(rest)
            .map(|(s, _)| s.to_string())
            .unwrap_or_default();
    } else if let Some(rest) = rest.strip_prefix("SYSTEM") {
        doctype.external = true;
        doctype.system_id = quoted_literal(rest)?.0.to_string();
    }
    Some(doctype)
}

/// A literal in quotes after optional whitespace, and the text after it.
fn quoted_literal(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start_matches(is_xml_space_char);
    let quote = text.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let body = &text[1..];
    let end = body.find(quote)?;
    Some((&body[..end], &body[end + 1..]))
}

fn is_xml_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_xml_space_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn trim_xml_space(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| !is_xml_space(b))
        .unwrap_or(bytes.len());
    &bytes[start..]
}
