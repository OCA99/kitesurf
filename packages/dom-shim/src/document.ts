// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Live and detached Document implementations; parser-backed documents live in parser.ts.

import {
  dom,
  liveDocument,
  liveWindow,
  windowProxy as window,
  getCurrentUrl,
  nodeFor,
  elementFor,
  isElementNode,
  isDoctypeNode,
  mintedNode,
  makeNodeList,
  makeHtmlCollection,
  makeChildrenCollection,
  activeElement,
  readyState,
  cookieString,
  cookieWrites,
  documentOpaqueOrigin,
  DOCUMENT_ID,
  scopedQuerySelector,
  scopedQuerySelectorAll,
  nextSyntheticId,
  fastpathMarkSpecial,
  createElementInternal,
  createElementNSInternal,
  createTextNodeInternal,
  createCommentInternal,
  createDocumentFragmentInternal,
  inScriptlessDocument,
  opts,
  customElementIsValue,
} from "./state.js";
import { applyDeclarativeShadowRoots } from "./element/shadow.js";
import {
  elemNs,
  xmlOwned,
  hostIdToDoc,
  elementOwnerIsHtml,
  nodeOwnerDoc,
  syntheticParent,
  fragmentIds,
  stampedPiIds,
  commentData,
  formBehindProxy,
  hasParsedHandle,
} from "./registries.js";
import { getInternalState } from "./internal-state.js";
import {
  ATTRIBUTE_NODE,
  ELEMENT_NODE,
  TEXT_NODE,
  PROCESSING_INSTRUCTION_NODE,
  COMMENT_NODE,
  DOCUMENT_NODE,
  DOCTYPE_NODE,
  DOCUMENT_FRAGMENT_NODE,
  HTML_NS,
  SVG_NS,
  DEFAULT_VIEWPORT_WIDTH_CSS_PX,
  DEFAULT_VIEWPORT_HEIGHT_CSS_PX,
  MAX_NODE_ANCESTOR_HOPS,
  DOCUMENT_POSITION_PRECEDING,
  DOCUMENT_POSITION_FOLLOWING,
  DOCUMENT_POSITION_CONTAINS,
  DOCUMENT_POSITION_CONTAINED_BY,
  notSupported,
} from "./constants.js";
import { createEditingEngine, type EditingEngine } from "./editing/implementation.js";
import type { ParsedDocument } from "./parser.js";
import type { Element } from "./element/element.js";
import type * as Idl from "./idl/types.generated.js";
import { cssEscape, cssString } from "./util/strings.js";
import { isHtmlTag } from "./element/html-tag.js";
import {
  validateAttrName,
  isValidXmlName,
  validatePIArgs,
  XML_NS,
  XMLNS_NS,
} from "./util/validation.js";
import { bumpMutationSeq } from "./mutations/seq.js";
import {
  markForceAsyncScript,
  markRuntimeCreatedScript,
  markWrittenScript,
} from "./mutations/observer.js";
import { addListener, removeListener, dispatchOnKey, reportException } from "./events/dispatch.js";
import {
  KsEvent,
  KsCustomEvent,
  KsHashChangeEvent,
  KsMouseEvent,
  KsKeyboardEvent,
  KsUIEvent,
  KsFocusEvent,
  KsCompositionEvent,
  KsBeforeUnloadEvent,
  KsDeviceMotionEvent,
  KsDeviceOrientationEvent,
  KsDragEvent,
  KsMessageEvent,
  KsStorageEvent,
  KsTextEvent,
  KsTouchEvent,
  eventState,
} from "./events/event.js";
import {
  AttrCls,
  filterByQualifiedName,
  makeStyleSheetList,
  adoptedStyleSheets,
  toAdoptedSheets,
  type DocumentFragmentImpl,
  type HtmlCollectionCls,
  type NodeListCls,
  rawElementFromPoint,
  retargetToRoot,
  elementsFromPointForRoot,
} from "./collections.js";
import { RangeImpl, getSelection, rangeAfterInsert, rangeBeforeRemove } from "./range.js";
import { NodeIterator, TreeWalker } from "./traversal.js";
import { createExpression, evaluateXPath } from "./xpath.js";
import { documentCharacterSet } from "./text-encoding.js";
import { applyLocalCookieWrite } from "./window.js";
import { getOrMakeSyntheticScript } from "./current-script.js";
import { animationsFor, getDocumentTimeline } from "./animations.js";
import {
  NodeBase,
  KsEventTarget,
  type TextNode,
  type CommentNode,
  DocumentTypeNode,
  adoptSubtree,
  stampOwnerDocument,
  cloneWrapper,
  assertDocumentInsertAllowed,
  compareDocumentPosition,
  documentBaseURI,
} from "./node-base.js";
import { __ks_documentImpl_location_get, __ks_documentImpl_location_set } from "./window.js";
import { ksInternals } from "./internals.js";
import { withCustomElementReactions } from "./custom-element-reactions.js";

function ksState() {
  return getInternalState();
}

// https://github.com/whatwg/dom/pull/1079 name productions. An element local
// name starts with an ASCII letter, or `:`, `_`, or a non-ASCII code point.
// A namespace prefix is non-empty and rejects only NUL, ASCII whitespace,
// "/", ">" and ":"; other control characters and "=" are allowed.
const VALID_ELEMENT_LOCAL_NAME =
  /^(?:[A-Za-z][^\0\t\n\f\r />]*|[:_\u0080-\u{10FFFF}][A-Za-z0-9\-.:_\u0080-\u{10FFFF}]*)$/u;
const VALID_NAMESPACE_PREFIX = /^[^\0\t\n\f\r />:]+$/;

function rootViewport(): { w: number; h: number } {
  try {
    const { viewportW, viewportH } = getInternalState();
    if (viewportW > 0 && viewportH > 0) return { w: viewportW, h: viewportH };
  } catch {}
  return {
    w: DEFAULT_VIEWPORT_WIDTH_CSS_PX,
    h: DEFAULT_VIEWPORT_HEIGHT_CSS_PX,
  };
}

function upgradeIfCustomElement(node: unknown, tag: string): void {
  const hook: unknown = ksInternals.upgradeCustomElement;
  if (typeof hook !== "function") return;
  try {
    hook(node, tag);
  } catch {}
}

// adoptNode and importNode must reject a shadow root but accept a plain
// DocumentFragment. The input is page-controlled, so every property read is
// narrowed first. blitz's shadowHostId is >= 0 only for real shadow roots.
function isShadowRootNode(node: unknown): boolean {
  if (node === null || typeof node !== "object") return false;
  if (!("nodeType" in node) || node.nodeType !== DOCUMENT_FRAGMENT_NODE) return false;
  if (!("_id" in node) || typeof node._id !== "number" || node._id < 0) {
    return false;
  }
  return dom.shadowHostId(node._id) >= 0;
}

const NODE_CONSTANTS = {
  ELEMENT_NODE,
  TEXT_NODE,
  PROCESSING_INSTRUCTION_NODE,
  COMMENT_NODE,
  DOCUMENT_NODE,
  DOCUMENT_TYPE_NODE: DOCTYPE_NODE,
  DOCUMENT_FRAGMENT_NODE,
  DOCUMENT_POSITION_PRECEDING,
  DOCUMENT_POSITION_FOLLOWING,
  DOCUMENT_POSITION_CONTAINS,
  DOCUMENT_POSITION_CONTAINED_BY,
};

function editingEngine(doc: DocumentImpl): EditingEngine {
  doc.__editing ??= createEditingEngine(
    doc,
    getSelection,
    // The untyped WPT engine also passes a parentNode that may not be an
    // element; the shim's getComputedStyle answers an empty style for it.
    (element) => liveWindow().getComputedStyle(element as Idl.Element),
    NODE_CONSTANTS,
  );
  return doc.__editing;
}

const CURRENT_SCRIPT_BODY_KEY_MATCH_THRESHOLD = 8;

// The fields `FontFaceSet` reads from a face added with `add()`.
interface FontFaceLike {
  family?: unknown;
  status?: unknown;
  weight?: unknown;
  style?: unknown;
  load?: () => Promise<unknown>;
}

interface DocumentFontSet extends KsEventTarget {
  readonly ready: Promise<DocumentFontSet>;
  readonly status: "loading" | "loaded";
  add(face: unknown): DocumentFontSet;
  delete(face: unknown): boolean;
  clear(): void;
  has(face: unknown): boolean;
  readonly size: number;
  forEach(
    callback: (face: unknown, face2: unknown, set: Set<unknown>) => void,
    thisArg?: unknown,
  ): void;
  load(font: string, text?: string): Promise<unknown[]>;
  check(font: string, text?: string): boolean;
  [Symbol.iterator](): IterableIterator<unknown>;
}

// Format lastModified in local time.
function formatLastModified(date: Date): string {
  const pad = (n: number, width = 2) => String(n).padStart(width, "0");
  return (
    `${pad(date.getMonth() + 1)}/${pad(date.getDate())}/${pad(date.getFullYear(), 4)} ` +
    `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
  );
}

function copyImportedAttributes(source: Element, destination: Element): void {
  const attrs = source.attributes;
  if (!attrs || typeof attrs.length !== "number") return;
  for (let i = 0; i < attrs.length; i++) {
    const attribute = attrs[i];
    if (!attribute) continue;
    if (attribute.namespaceURI) {
      destination.setAttributeNS(attribute.namespaceURI, attribute.name, attribute.value);
    } else {
      destination.setAttribute(attribute.name, attribute.value);
    }
  }
}

interface DocumentImpl
  extends
    Pick<
      Idl.Document,
      | "location"
      | "URL"
      | "documentURI"
      | "modelContext"
      | Extract<keyof Idl.Document, `on${string}`>
      | Exclude<SharedDocumentMember, "textContent">
    >,
    SharedDocumentTypeGaps {}

type ForeignDocumentMethod =
  | "querySelector"
  | "querySelectorAll"
  | "getElementById"
  | "getElementsByTagName";
const DOCTYPE_KEYWORD_RE = /^\s*(public|system)/i;
const QUOTED_ID_RE = /^\s*("([^"]*)"|'([^']*)')/;

// The public and system identifiers of a `<!doctype ...>` tail, in either the
// `PUBLIC "p" "s"` or `SYSTEM "s"` form.
function parseDoctypeIdentifiers(rest: string): { publicId: string; systemId: string } {
  const keyword = DOCTYPE_KEYWORD_RE.exec(rest);
  if (!keyword) return { publicId: "", systemId: "" };
  let after = rest.slice(keyword[0].length);
  const first = QUOTED_ID_RE.exec(after);
  if (!first) return { publicId: "", systemId: "" };
  const value = first[2] ?? first[3] ?? "";
  after = after.slice(first[0].length);
  if ((keyword[1] ?? "").toLowerCase() !== "public") return { publicId: "", systemId: value };
  const second = QUOTED_ID_RE.exec(after);
  return { publicId: value, systemId: second?.[2] ?? second?.[3] ?? "" };
}

// HTML §13.2.6.4.1: a non-`html` name is quirks mode, as is the HTML 4.01
// Transitional public identifier when no system identifier follows it.
function doctypeCompatMode(
  name: string,
  publicId: string,
  systemId: string,
): "CSS1Compat" | "BackCompat" {
  if (name !== "html") return "BackCompat";
  if (publicId === "" || systemId !== "") return "CSS1Compat";
  return /^-\/\/w3c\/\/dtd html 4\.01 transitional\/\//i.test(publicId)
    ? "BackCompat"
    : "CSS1Compat";
}

// DOMPurify calls document.getElementsByTagName on a parsed document, which
// must not answer from the live DOM. Such a receiver (a registered parsed
// document) answers with its own method. It isn't a DocumentImpl, whatever the
// method's `this` type says, so the cast below carries the same fiction.
function foreignDocumentMethod<K extends ForeignDocumentMethod>(
  self: unknown,
  name: K,
): DocumentImpl[K] | null {
  if (!self || typeof self !== "object" || !hasParsedHandle(self)) return null;
  const method: unknown = Reflect.get(self, name);
  if (typeof method !== "function" || method === DocumentImpl.prototype[name]) return null;
  return method as DocumentImpl[K];
}

const documentStyleSheets = new WeakMap<object, ReturnType<typeof makeStyleSheetList>>();

const GENERIC_FONT_FAMILIES = new Set([
  "serif",
  "sans-serif",
  "monospace",
  "cursive",
  "fantasy",
  "system-ui",
  "ui-serif",
  "ui-sans-serif",
  "ui-monospace",
  "ui-rounded",
  "math",
  "emoji",
  "fangsong",
]);

const FONT_SIZE_RE =
  /^(?:[+-]?(?:\d+\.?\d*|\.\d+)(?:px|pt|pc|em|rem|ex|ch|vh|vw|vmin|vmax|%|cm|mm|in|q))$/i;
const FONT_SIZE_KEYWORD_RE =
  /^(?:xx-small|x-small|small|medium|large|x-large|xx-large|xxx-large|smaller|larger)$/i;

function splitFontFamilyList(input: string): string[] {
  const families: string[] = [];
  let start = 0;
  let quote = "";
  for (let i = 0; i <= input.length; i++) {
    const ch = i < input.length ? input[i] : ",";
    if (quote) {
      if (ch === quote && input[i - 1] !== "\\") quote = "";
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === ",") {
      const raw = input.slice(start, i).trim();
      const unquoted =
        raw.length >= 2 &&
        ((raw[0] === '"' && raw[raw.length - 1] === '"') ||
          (raw[0] === "'" && raw[raw.length - 1] === "'"))
          ? raw.slice(1, -1).trim()
          : raw;
      if (unquoted.length > 0 && !GENERIC_FONT_FAMILIES.has(unquoted.toLowerCase())) {
        families.push(unquoted);
      }
      start = i + 1;
    }
  }
  return families;
}

// Parse a CSS `font` shorthand for `document.fonts.load(font, text = " ")` into the family list,
// italic flag, weight (1..=1000, default 400), and sample text.
function parseFontLoadRequest(
  font: string,
  text?: string,
): { families: string[]; italic: boolean; weight: number; text: string } {
  const sampleText = text === undefined ? " " : String(text);
  const src = String(font ?? "").trim();
  const tokens: { text: string; end: number }[] = [];
  const tokenRe = /\S+/g;
  let match: RegExpExecArray | null;
  while ((match = tokenRe.exec(src)) !== null) {
    tokens.push({ text: match[0], end: match.index + match[0].length });
    if (match[0].includes('"') || match[0].includes("'")) break;
  }

  let sizeIdx = -1;
  for (let i = 0; i < tokens.length; i++) {
    const base = tokens[i].text.replace(/\/.*$/, "");
    if (FONT_SIZE_RE.test(base) || FONT_SIZE_KEYWORD_RE.test(base)) {
      sizeIdx = i;
      break;
    }
  }
  if (sizeIdx < 0) {
    return { families: [], italic: false, weight: 400, text: sampleText };
  }

  let italic = false;
  let weight = 400;
  for (let i = 0; i < sizeIdx; i++) {
    const token = tokens[i].text.toLowerCase();
    if (token === "italic" || token === "oblique") {
      italic = true;
    } else if (token === "bold" || token === "bolder") {
      weight = 700;
    } else if (token === "lighter") {
      // CSS Fonts 4 §5.2.1 relative weights. `document.fonts.load()` has no element context, so
      // the inherited weight is the initial 400, whose `lighter` result is 100 (`bolder` is 700).
      weight = 100;
    } else if (/^\d+(?:\.\d+)?$/.test(token)) {
      const n = Math.round(Number(token));
      if (n >= 1 && n <= 1000) weight = n;
    }
  }

  let familyStart = tokens[sizeIdx].end;
  // Skip optional `/ line-height` when separated by whitespace (`16px / 1.5 Roboto`).
  if (!tokens[sizeIdx].text.includes("/")) {
    const rest = src.slice(familyStart);
    const slashMatch = /^\s*\/\s*\S+/.exec(rest);
    if (slashMatch) familyStart += slashMatch[0].length;
  }

  return {
    families: splitFontFamilyList(src.slice(familyStart)),
    italic,
    weight,
    text: sampleText,
  };
}

class DocumentImpl extends NodeBase implements Idl.Document {
  // Storage behind the childNodes, doctype and implementation accessors.
  declare _doctype: DocumentTypeNode | undefined;
  declare _writtenDoctype: { name: string; publicId: string; systemId: string } | null | undefined;
  declare _docChildNodes: NodeListCls<NodeBase> | undefined;
  declare _doctypeMarker: string | null;
  declare _implementation: DOMImplementationCls | undefined;
  // Set on createHTMLDocument documents; undefined on the live document.
  declare _baseUrl: string;
  // Lazy cache for the `fonts` getter.
  declare __fontFaceSet: DocumentFontSet | undefined;
  declare __editing: EditingEngine | undefined;
  constructor() {
    super(DOCUMENT_ID, {
      nodeType: DOCUMENT_NODE,
      nodeName: "#document",
      localName: "",
      nodeValue: "",
    });
    // location is [LegacyUnforgeable]: an own non-configurable accessor on
    // each instance. All instances share one getter and setter function,
    // as WebIDL requires. Assigning a string forwards to location.href.
    Object.defineProperty(this, "location", {
      get: __ks_documentImpl_location_get,
      set: __ks_documentImpl_location_set,
      enumerable: true,
      configurable: false,
    });
    // Own non-configurable accessors, so page JS can't spoof page identity
    // with defineProperty. They read the live URL so pushState shows up.
    Object.defineProperty(this, "URL", {
      get: () => getCurrentUrl(),
      enumerable: true,
      configurable: false,
    });
    Object.defineProperty(this, "documentURI", {
      get: () => getCurrentUrl(),
      enumerable: true,
      configurable: false,
    });
    Object.defineProperty(this, "baseURI", {
      get: () => documentBaseURI(getCurrentUrl()),
      enumerable: true,
      configurable: false,
    });
    Object.defineProperty(this, "defaultView", {
      get: () => window,
      enumerable: true,
      configurable: false,
    });
  }
  get nodeName() {
    return "#document";
  }
  // A clone of the live document is a DetachedDocument holding a deep clone
  // of <html>, or an empty one when there is no <html> to clone.
  // Limitation: the clone is always deep.
  cloneNode(_deep?: boolean) {
    const doc = new DetachedDocument();
    Object.defineProperty(doc, "_isHtml", {
      value: true,
      writable: false,
      enumerable: false,
    });
    const htmlId = dom.querySelector("html");
    const cloneId = htmlId < 0 ? 0 : dom.deepCloneNode(htmlId);
    if (cloneId === 0) return doc;
    // Move the clone under the doc's host element and register it in
    // _topChildren: documentElement reads _topChildren, not the host's
    // wasm children.
    try {
      dom.appendChildNode(doc._hostId, cloneId);
    } catch {}
    const htmlWrap = nodeFor(cloneId);
    if (htmlWrap) doc._topChildren.push(htmlWrap);
    return doc;
  }
  get title() {
    return dom.title();
  }
  set title(value) {
    const s = value == null ? "" : String(value);
    let t = Array.prototype.find.call(
      this.getElementsByTagName("title"),
      (el: { namespaceURI?: string | null }) => el.namespaceURI === HTML_NS,
    );
    if (!t) {
      const head = this.head;
      if (!head) return;
      t = this.createElement("title");
      head.appendChild(t);
    }
    t.textContent = s;
  }
  get readyState() {
    return readyState;
  }
  get characterSet() {
    return documentCharacterSet();
  }
  get charset() {
    return documentCharacterSet();
  }
  get inputEncoding() {
    return documentCharacterSet();
  }
  get contentType() {
    return opts?.contentType || "text/html";
  }
  // A Document's ownerDocument is null. NodeBase's default would return
  // the live document itself.
  get ownerDocument() {
    return null;
  }
  // Reads return the local cookie string, seeded at navigate. Writes apply
  // locally so a read sees them at once, and queue the raw line for the
  // parent to replay into the jar.
  // An opaque-origin document has no cookie store, as in Chrome.
  get cookie() {
    if (documentOpaqueOrigin) {
      throw new DOMException(
        "Failed to read the 'cookie' property from 'Document': The document is sandboxed and lacks the 'allow-same-origin' flag.",
        "SecurityError",
      );
    }
    return cookieString;
  }
  get referrer() {
    return typeof opts?.referrer === "string" ? opts.referrer : "";
  }
  set cookie(value) {
    if (documentOpaqueOrigin) {
      throw new DOMException(
        "Failed to set the 'cookie' property on 'Document': The document is sandboxed and lacks the 'allow-same-origin' flag.",
        "SecurityError",
      );
    }
    const raw = String(value ?? "");
    if (!raw) return;
    applyLocalCookieWrite(raw);
    cookieWrites.push(raw);
  }
  // Blitz drops doctypes during parse, so keep a synthetic node for this document.
  get doctype(): DocumentTypeNode | null {
    const info = this._writtenDoctype !== undefined ? this._writtenDoctype : opts?.doctypeInfo;
    // A null hint says the source has no doctype; undefined keeps the
    // marker-based fallback for callers that do not pass the hint.
    if (info === null && !this._doctypeMarker) return null;
    if (!this._doctype) {
      const { name, publicId, systemId } = info ?? { name: "html", publicId: "", systemId: "" };
      const synth: DocumentTypeNode = Object.create(DocumentTypeNode.prototype);
      Object.defineProperty(synth, "_info", {
        value: {
          nodeType: DOCTYPE_NODE,
          nodeName: name,
          localName: "",
          nodeValue: "",
        },
        enumerable: false,
      });
      Object.defineProperty(synth, "_id", {
        value: nextSyntheticId(),
        enumerable: false,
      });
      Object.defineProperty(synth, "name", {
        value: name,
        enumerable: false,
      });
      Object.defineProperty(synth, "publicId", {
        value: publicId,
        enumerable: false,
      });
      Object.defineProperty(synth, "systemId", {
        value: systemId,
        enumerable: false,
      });
      Object.defineProperty(this, "_doctype", {
        value: synth,
        writable: true,
        configurable: true,
        enumerable: false,
      });
      syntheticParent.set(synth, this);
      nodeOwnerDoc.set(synth, this);
      return synth;
    }
    return this._doctype;
  }
  // Keep the synthetic doctype at its source position without changing Blitz's XHTML sniff.
  get childNodes(): NodeListCls<NodeBase> {
    if (!this._docChildNodes) {
      const self = this;
      const id = this._id;
      const list = makeNodeList(() => {
        const ids = Array.from(dom.childIds(id));
        const wasmKids = ids.map((cid) => nodeFor(cid)).filter((n): n is NodeBase => n !== null);
        // Keep the marker at its source position; leading comments alter Blitz's XHTML sniff.
        let doctypeIdx = self._doctypeMarker
          ? wasmKids.findIndex(
              (n) => n?.nodeType === COMMENT_NODE && n.data === self._doctypeMarker,
            )
          : -1;
        if (doctypeIdx >= 0) {
          wasmKids.splice(doctypeIdx, 1);
        } else {
          doctypeIdx = wasmKids.findIndex((n) => n && n.nodeType === ELEMENT_NODE);
          if (doctypeIdx < 0) doctypeIdx = wasmKids.length;
        }
        const doctype = self.doctype;
        if (!doctype || syntheticParent.get(doctype) !== self) return wasmKids;
        return [...wasmKids.slice(0, doctypeIdx), doctype, ...wasmKids.slice(doctypeIdx)];
      });
      Object.defineProperty(this, "_docChildNodes", {
        value: list,
        writable: false,
        enumerable: false,
      });
      return list;
    }
    return this._docChildNodes;
  }

  // Reject document roots before changing node ownership.
  adoptNode(node: NodeBase) {
    if (node == null || typeof node !== "object") {
      throw new TypeError("adoptNode: argument must be a Node");
    }
    if (node.nodeType === DOCUMENT_NODE) {
      throw new DOMException("adoptNode: cannot adopt a Document", "NotSupportedError");
    }
    // Adopting a shadow root is a HierarchyRequestError.
    if (isShadowRootNode(node)) {
      throw new DOMException("adoptNode: cannot adopt a ShadowRoot", "HierarchyRequestError");
    }
    if (node instanceof AttrCls && node._ownerElement) {
      node._ownerElement.removeAttributeNode(node);
    } else {
      const parent = node.parentNode;
      if (parent) {
        try {
          parent.removeChild(node);
        } catch {}
      }
    }
    adoptSubtree(this, node);
    return node;
  }

  // Partial importNode: elements, text, comments, attrs, doctypes and fragments.
  // The clone is not in xmlOwned, so tagName follows HTML rules.
  importNode(
    node: NodeBase,
    deep?: boolean | Idl.ImportNodeOptions,
  ): ReturnType<NodeBase["cloneNode"]> {
    if (!node) throw notSupported("importNode: node is null/undefined");
    // Importing a shadow root is a NotSupportedError.
    if (isShadowRootNode(node)) {
      throw new DOMException("importNode: cannot import a ShadowRoot", "NotSupportedError");
    }
    if (node.nodeType === ELEMENT_NODE) {
      // An element clones through createElementNS, which records its
      // namespace and qualified name; only attribute names and values are
      // copied.
      const el = node as Element;
      const ns = el.namespaceURI || HTML_NS;
      const localName = el.localName || el._info?.localName || "";
      const prefix = el.prefix || null;
      const qname = prefix ? `${prefix}:${localName}` : localName;
      const clone = this.createElementNS(ns, qname);
      try {
        copyImportedAttributes(el, clone);
      } catch {}
      if (deep && node.childNodes) {
        for (let i = 0; i < node.childNodes.length; i++) {
          const child = node.childNodes[i];
          const childClone = this.importNode(child, true);
          // A child is never a document, so its import is a wrapper (with an _id).
          if (childClone && "_id" in childClone) clone.appendChild(childClone);
        }
      }
      return clone;
    }
    if (node.nodeType === TEXT_NODE) {
      return this.createTextNode(node.nodeValue || node.textContent || "");
    }
    if (node.nodeType === COMMENT_NODE) {
      return this.createComment(node.nodeValue || "");
    }
    if (node.nodeType === ATTRIBUTE_NODE) {
      // Attr. AttrCls.cloneNode copies namespace, prefix, localName and value
      // and leaves ownerElement null, as importNode requires.
      if (typeof node.cloneNode === "function") {
        const attr = node.cloneNode(true);
        if (attr) stampOwnerDocument(attr, this);
        return attr;
      }
    }
    if (node.nodeType === DOCTYPE_NODE && node instanceof DocumentTypeNode) {
      const doctype = node.cloneNode();
      adoptSubtree(this, doctype);
      return doctype;
    }
    if (node.nodeType === DOCUMENT_FRAGMENT_NODE) {
      const frag = this.createDocumentFragment();
      if (deep && node.childNodes) {
        for (let i = 0; i < node.childNodes.length; i++) {
          const childClone = this.importNode(node.childNodes[i], true);
          // A child is never a document, so its import is a wrapper (with an _id).
          if (childClone && "_id" in childClone) frag.appendChild(childClone);
        }
      }
      return frag;
    }
    // Limitation: other node types return null.
    return null;
  }

  get documentElement() {
    const id = dom.querySelector("html");
    if (id < 0) return null;
    const el = elementFor(id);
    if (!el) return null;
    if (!el.rootStamped) {
      const proto = (name: string): (() => number) | null => {
        let p: object | null = Object.getPrototypeOf(el);
        while (p) {
          const d = Object.getOwnPropertyDescriptor(p, name);
          if (d && typeof d.get === "function") return d.get as () => number;
          p = Object.getPrototypeOf(p);
        }
        return null;
      };
      const scrollW = proto("scrollWidth");
      const scrollH = proto("scrollHeight");
      const stamp = (name: string, get: () => number) => {
        try {
          Object.defineProperty(el, name, { get, configurable: true, enumerable: false });
        } catch {}
      };
      stamp("clientWidth", () => rootViewport().w);
      stamp("clientHeight", () => rootViewport().h);
      stamp("scrollWidth", () =>
        Math.max(rootViewport().w, scrollW ? Math.round(scrollW.call(el)) : 0),
      );
      stamp("scrollHeight", () =>
        Math.max(rootViewport().h, scrollH ? Math.round(scrollH.call(el)) : 0),
      );
      Object.defineProperty(el, "rootStamped", {
        value: true,
        configurable: true,
        enumerable: false,
      });
    }
    return el;
  }
  get head(): Element | null {
    const id = dom.querySelector("head");
    const el = id >= 0 ? elementFor(id) : null;
    return isHtmlTag(el, "head") ? el : null;
  }
  get body(): Element | null {
    const id = dom.querySelector("body");
    const el = id >= 0 ? elementFor(id) : null;
    return isHtmlTag(el, "body") ? el : null;
  }
  // ParentNode mixin members. children is a live HTMLCollection of the
  // element nodes in childNodes.
  get children(): Idl.HTMLCollection {
    return makeChildrenCollection(this._id);
  }
  get firstElementChild(): Idl.Element | null {
    const docEl = this.documentElement;
    if (docEl) return docEl;
    const cid = dom.firstElementChildId(this._id);
    return cid >= 0 ? elementFor(cid) : null;
  }
  get lastElementChild(): Idl.Element | null {
    const cid = dom.lastElementChildId(this._id);
    return cid >= 0 ? elementFor(cid) : null;
  }
  get childElementCount(): number {
    return dom.childElementCount(this._id);
  }
  // document.forms is a live, tree-ordered collection with indexed and
  // named access by id or name.
  get forms() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("form");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  get applets() {
    return makeHtmlCollection(() => []);
  }
  // Plugins never render, but pages probe document.embeds.length.
  get embeds() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("embed");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  get scripts() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("script");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  get images() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("img");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  get links() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("a[href], area[href]");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  get anchors() {
    return makeHtmlCollection(() => {
      const ids = dom.querySelectorAll("a[name]");
      const out: Element[] = [];
      for (const id of ids) {
        const n = elementFor(id);
        if (n) out.push(n);
      }
      return out;
    });
  }
  // One live list per document, one sheet per <style> or stylesheet <link>.
  // CSS-in-JS libraries iterate it at boot. insertRule mirrors rules into
  // the owning <style> so blitz paints them.
  get styleSheets(): ReturnType<typeof makeStyleSheetList> {
    let list = documentStyleSheets.get(this);
    if (!list) {
      list = makeStyleSheetList();
      documentStyleSheets.set(this, list);
    }
    return list;
  }
  // A Proxy over a real array that mirrors each adopted sheet into a
  // hidden <style> in <head>, so stylo's cascade sees the rules.
  get adoptedStyleSheets() {
    return adoptedStyleSheets;
  }
  // The IDL's type; the page's value is not checked beyond being iterable.
  set adoptedStyleSheets(v: Idl.CSSStyleSheet[]) {
    const sheets = toAdoptedSheets(v);
    adoptedStyleSheets.splice(0, adoptedStyleSheets.length, ...sheets);
  }
  // body when nothing has focus.
  get activeElement() {
    return activeElement || this.body || null;
  }
  get timeline(): ReturnType<typeof getDocumentTimeline> {
    return getDocumentTimeline();
  }
  getAnimations(): ReturnType<typeof animationsFor> {
    return animationsFor(this, true);
  }

  querySelector(selector: string): Element | null {
    if (arguments.length < 1) {
      throw new TypeError(
        "Failed to execute 'querySelector' on 'Document': 1 argument required, but only 0 present.",
      );
    }
    // Cross-doc receiver, see getElementsByTagName.
    const foreign = foreignDocumentMethod(this, "querySelector");
    if (foreign) return foreign.call(this, selector);
    return scopedQuerySelector(DOCUMENT_ID, selector);
  }
  querySelectorAll(selector: string): NodeListCls<Element> {
    if (arguments.length < 1) {
      throw new TypeError(
        "Failed to execute 'querySelectorAll' on 'Document': 1 argument required, but only 0 present.",
      );
    }
    const foreign = foreignDocumentMethod(this, "querySelectorAll");
    if (foreign) return foreign.call(this, selector);
    return scopedQuerySelectorAll(DOCUMENT_ID, selector);
  }
  getElementById(id: string): Element | null {
    // Cross-doc receiver, see getElementsByTagName.
    const foreign = foreignDocumentMethod(this, "getElementById");
    if (foreign) return foreign.call(this, id);
    // DOMString conversion: null searches for "null". No element matches "".
    const key = String(id);
    if (key === "") return null;
    const nid = dom.getElementById(key);
    return nid >= 0 ? elementFor(nid) : null;
  }
  getElementsByTagName(name: string): HtmlCollectionCls {
    const foreign = foreignDocumentMethod(this, "getElementsByTagName");
    if (foreign) return foreign.call(this, name);
    // Filter `*` in JS: the wasm case-insensitive selector is wrong for
    // non-ASCII tags (see Element.getElementsByTagName).
    const qname = String(name);
    return makeHtmlCollection(() => {
      try {
        const cand = Array.from<Element>(scopedQuerySelectorAll(DOCUMENT_ID, "*"));
        if (qname === "*") return cand;
        return filterByQualifiedName(cand, qname);
      } catch {
        return [];
      }
    });
  }
  getElementsByTagNameNS(namespace: string | null, localName: string) {
    // An empty namespace means null.
    const ns =
      namespace === null || namespace === undefined || namespace === "" ? null : String(namespace);
    const ln = String(localName);
    return makeHtmlCollection(() => {
      try {
        const cand = Array.from(scopedQuerySelectorAll(DOCUMENT_ID, "*"));
        return cand.filter((el) => {
          const elNs = el.namespaceURI || null;
          if (ns !== "*" && elNs !== ns) return false;
          if (ln === "*") return true;
          return (el.localName || "") === ln;
        });
      } catch {
        return [];
      }
    });
  }
  // github's Turbo anchor resolver calls getElementsByName(t)[0].
  // Limitation: returns a static Array, not a live NodeList.
  getElementsByName(name: string): Element[] {
    const t = String(name);
    if (t === "") return [];
    try {
      return Array.from(dom.querySelectorAll(`[name=${cssString(t)}]`))
        .map((id) => elementFor(id))
        .filter((n): n is Element => n !== null);
    } catch {
      return [];
    }
  }
  getElementsByClassName(name: string) {
    // Split on ASCII whitespace only (see the Element variant).
    const cls = String(name)
      .split(/[\t\n\f\r ]+/)
      .filter(Boolean);
    if (cls.length === 0) return makeHtmlCollection(() => []);
    const sel = cls.map((c) => "." + cssEscape(c)).join("");
    return makeHtmlCollection(() => {
      try {
        return Array.from<Element>(scopedQuerySelectorAll(DOCUMENT_ID, sel));
      } catch {
        return [];
      }
    });
  }

  // ----- Document mutation surface --------------------------------
  // Detached nodes remain in the wasm tree until navigation discards the isolate.
  createElement(localName: string, options?: string | Idl.ElementCreationOptions): Element;
  createElement(tagName: string, options?: string | Idl.ElementCreationOptions): Element {
    const t = String(tagName);
    if (t.length === 0 || !isValidXmlName(t)) {
      throw new DOMException(
        "createElement: '" + t + "' is not a valid Name",
        "InvalidCharacterError",
      );
    }
    // DOM 4.5: an HTML document ASCII-lowercases the name; an XML/XHTML
    // document keeps it, so createElement("I") and createElement("i") stay
    // distinct there. Both create an element in the HTML namespace.
    const isHtmlDocument = this.contentType === "text/html";
    const localName = isHtmlDocument ? t.replace(/[A-Z]/g, (c) => c.toLowerCase()) : t;
    // The HTML entry point lowercases its wasm tag; the verbatim one keeps
    // the case an XML document needs for selectors and serialization.
    const id = isHtmlDocument
      ? dom.createElement(localName)
      : dom.createElementVerbatim(localName, HTML_NS);
    if (localName === "script") {
      markRuntimeCreatedScript(id);
      markForceAsyncScript(id);
    }
    // HTML elements with pure-ASCII names match wasm's lowercase localName and
    // uppercase nodeName, so elemNs is only needed for XML documents or non-ASCII
    // names (where Rust's to_lowercase differs from ASCII lowercasing).
    let nonAscii = false;
    if (isHtmlDocument) {
      for (let i = 0; i < localName.length; i++) {
        if (localName.charCodeAt(i) > 0x7f) {
          nonAscii = true;
          break;
        }
      }
    }
    if (!isHtmlDocument || nonAscii) {
      // createElement never splits on a colon: prefix is null. viaNS=false
      // keeps the localName getter from slicing the qname.
      elemNs.set(id, {
        qname: localName,
        ns: HTML_NS,
        viaNS: false,
      });
    }
    // The fast path answers from the wasm node name, not this qname; keep it
    // away from an XML element whose case it cannot reproduce.
    if (!isHtmlDocument) fastpathMarkSpecial(id);
    const node = mintedNode(id, ELEMENT_NODE);
    if (typeof options === "object" && options !== null && typeof options.is === "string") {
      customElementIsValue.set(node, options.is);
    }
    // A defined custom element is constructed synchronously, so its
    // constructor has run when createElement returns. github's behaviors.js
    // reads `createElement("turbo-frame").delegate`, set in the constructor.
    // No connectedCallback: the element is detached.
    upgradeIfCustomElement(node, localName);
    return node;
  }

  createElementNS(
    namespace: string | null,
    qualifiedName: string,
    options?: string | Idl.ElementCreationOptions,
  ): Element;
  createElementNS(namespaceURI: string | null, qualifiedName: string): Element {
    const ns = namespaceURI == null || namespaceURI === "" ? null : String(namespaceURI);
    const qn = String(qualifiedName === undefined ? "undefined" : qualifiedName);
    // Split on the first colon; later colons stay in the local part.
    // https://github.com/whatwg/dom/pull/1079 checks the local name and prefix
    // separately, and only NUL, ASCII whitespace, "/" and ">" are rejected.
    const colon = qn.indexOf(":");
    const prefix = colon >= 0 ? qn.slice(0, colon) : null;
    const local = colon >= 0 ? qn.slice(colon + 1) : qn;
    if (
      !VALID_ELEMENT_LOCAL_NAME.test(local) ||
      (prefix !== null && !VALID_NAMESPACE_PREFIX.test(prefix))
    ) {
      throw new DOMException(
        "createElementNS: '" + qn + "' is not a valid qualified name",
        "InvalidCharacterError",
      );
    }
    if (prefix && !ns) {
      throw new DOMException(
        "createElementNS: prefix '" + prefix + "' requires a non-null namespace",
        "NamespaceError",
      );
    }
    if (prefix === "xml" && ns !== XML_NS) {
      throw new DOMException(
        "createElementNS: 'xml' prefix is reserved for the XML namespace",
        "NamespaceError",
      );
    }
    if ((qn === "xmlns" || prefix === "xmlns") && ns !== XMLNS_NS) {
      throw new DOMException(
        "createElementNS: 'xmlns' qualifies only the XMLNS namespace",
        "NamespaceError",
      );
    }
    if (ns === XMLNS_NS && qn !== "xmlns" && prefix !== "xmlns") {
      throw new DOMException(
        "createElementNS: XMLNS namespace requires the 'xmlns' qname or prefix",
        "NamespaceError",
      );
    }
    const isHtmlNs = ns === HTML_NS;
    const localForWasm = isHtmlNs ? local.replace(/[A-Z]/g, (c) => c.toLowerCase()) : local;
    // Stylo's namespace selectors (`|div`, `*|div`) need the real namespace,
    // including "no namespace".
    const nsForWasm = ns == null ? "" : String(ns);
    const nameForWasm = prefix === null ? localForWasm : prefix + ":" + localForWasm;
    if (ns === SVG_NS && local === "text") {
      try {
        ksInternals.demandFontOutlines?.();
      } catch {}
    }
    const id = dom.createElementNS(nsForWasm, nameForWasm);
    // Keyed by node id so the namespace survives a new wrapper.
    elemNs.set(id, {
      qname: qn,
      ns,
      viaNS: true,
    });
    // The namespace lives in elemNs, not in blitz, so the boa-to-blitz
    // fast path must never answer for this node (fastpath.ts).
    fastpathMarkSpecial(id);
    const node = mintedNode(id, ELEMENT_NODE);
    if (isHtmlNs) upgradeIfCustomElement(node, localForWasm);
    return node;
  }
  createTextNode(data: string): TextNode {
    // WebIDL DOMString conversion preserves "null" and "undefined".
    const id = dom.createTextNode(String(data));
    return mintedNode(id, TEXT_NODE);
  }
  // Blitz has no detached attributes, so this builds the same Attr object
  // that .attributes uses, with no owner element.
  createAttribute(name: string) {
    // WebIDL DOMString conversion preserves "null" and "undefined".
    const nm = String(name);
    validateAttrName(nm);
    // The live document is HTML, so ASCII-lowercase the name.
    const finalName = nm.replace(/[A-Z]/g, (c) => c.toLowerCase());
    const attr: AttrCls = Object.create(AttrCls.prototype);
    attr._name = finalName;
    attr._value = "";
    attr._nodeValue = "";
    attr._textContent = "";
    attr._namespaceURI = null;
    attr._prefix = null;
    attr._localName = finalName;
    attr._ownerElement = null;
    stampOwnerDocument(attr, this);
    return attr;
  }
  createComment(data: string): CommentNode {
    // WebIDL DOMString conversion preserves "null" and "undefined".
    const text = String(data);
    const id = dom.createComment(text);
    // Blitz's create_comment_node takes no data, so keep it here.
    commentData.set(id, text);
    return mintedNode(id, COMMENT_NODE);
  }
  // Limitation: wasm has no PI nodes, so a PI is a Text node stamped with
  // nodeType 7, nodeName and target. DetachedDocument does the same.
  createProcessingInstruction(target: string, data: string): TextNode & Idl.ProcessingInstruction {
    validatePIArgs(target, data);
    const t = this.createTextNode(String(data ?? ""));
    Object.defineProperty(t, "nodeType", { value: 7, enumerable: false, configurable: true });
    Object.defineProperty(t, "nodeName", {
      value: String(target ?? ""),
      enumerable: false,
      configurable: true,
    });
    Object.defineProperty(t, "target", {
      value: String(target ?? ""),
      configurable: true,
    });
    // Element.textContent skips stamped PI ids. The id stays live because
    // setting textContent detaches nodes without dropping them.
    if (t && t._id != null && t._id >= 0) stampedPiIds.add(t._id);
    // The stamps above make the text node a processing instruction.
    return t as TextNode & Idl.ProcessingInstruction;
  }
  // A CDATA section is only creatable in a non-HTML document (e.g. XHTML/XML).
  // https://dom.spec.whatwg.org/#dom-document-createcdatasection
  createCDATASection(data: string): Idl.CDATASection {
    if (this.contentType === "text/html") {
      throw new DOMException(
        "createCDATASection: CDATA sections are not supported in HTML documents",
        "NotSupportedError",
      );
    }
    const str = String(data);
    if (str.includes("]]>")) {
      throw new DOMException(
        "createCDATASection: data must not contain ']]>'",
        "InvalidCharacterError",
      );
    }
    const t = this.createTextNode(str);
    Object.defineProperty(t, "nodeType", { value: 4, enumerable: false });
    Object.defineProperty(t, "nodeName", {
      value: "#cdata-section",
      enumerable: false,
    });
    return t as Idl.CDATASection;
  }
  // The wasm node is a <div>; fragmentIds makes nodeFor wrap it as a
  // DocumentFragment. Limitation: a "div" selector can match the fragment.
  createDocumentFragment(): DocumentFragmentImpl {
    const id = dom.createElement("div");
    fragmentIds.add(id);
    return mintedNode(id, DOCUMENT_FRAGMENT_NODE);
  }
  createTreeWalker(root: Idl.Node, whatToShow?: number, filter?: Idl.NodeFilter | null) {
    // A non-Node root is a TypeError. A numeric nodeType stands in for the
    // brand check.
    if (root == null || typeof root.nodeType !== "number") {
      throw new TypeError("createTreeWalker: root must be a Node");
    }
    // Only undefined takes the SHOW_ALL default; null converts to 0.
    const w = whatToShow === undefined ? 0xffffffff : whatToShow >>> 0;
    return new TreeWalker(root, w, filter === undefined ? null : filter);
  }
  createNodeIterator(root: Idl.Node, whatToShow?: number, filter?: Idl.NodeFilter | null) {
    if (root == null || typeof root.nodeType !== "number") {
      throw new TypeError("createNodeIterator: root must be a Node");
    }
    const w = whatToShow === undefined ? 0xffffffff : whatToShow >>> 0;
    return new NodeIterator(root, w, filter === undefined ? null : filter);
  }
  // Insert `document.write()` markup after the active body `<script>` in write
  // order, falling back to `body`/`documentElement` when reopened or outside `body`.
  // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-document-write
  _resolveWriteInsertionPoint(): { host: NodeBase; before: NodeBase | null } | null {
    const body = this.body;
    const script = this._reopened ? null : this.currentScript;
    const parent = script instanceof NodeBase ? script.parentNode : null;
    if (
      body &&
      script instanceof NodeBase &&
      typeof script._id === "number" &&
      parent instanceof NodeBase &&
      (parent === body || body.contains(parent))
    ) {
      let anchor: NodeBase | null = this._writeAnchors.has(script._id)
        ? (this._writeAnchors.get(script._id) ?? null)
        : script.nextSibling;
      if (anchor && anchor.parentNode !== parent) {
        anchor = script.nextSibling;
      }
      this._writeAnchors.set(script._id, anchor);
      return { host: parent, before: anchor };
    }
    const host = body || this.documentElement;
    return host ? { host, before: null } : null;
  }
  // document.write() after document.open() may begin with the document's doctype. The
  // first non-empty write decides the compat mode; a write without a doctype is quirks.
  _applyWrittenDoctype(markup: string): void {
    const trimmed = markup.replace(/^(?:\s|<!--[\s\S]*?-->)+/, "");
    if (trimmed.length === 0) return;
    this._awaitingDoctype = false;
    const match = /^<!doctype(?:\s+([^\s>]+)|([^\s>]+))?([^>]*)>/i.exec(trimmed);
    if (!match) {
      this._writtenCompatMode = "BackCompat";
      return;
    }
    const name = (match[1] ?? match[2] ?? "").toLowerCase();
    const { publicId, systemId } = parseDoctypeIdentifiers(match[3] ?? "");
    this._writtenDoctype = { name, publicId, systemId };
    this._writtenCompatMode = doctypeCompatMode(name, publicId, systemId);
    this._doctype = undefined;
  }
  // Limitation: write() runs after parse rather than feeding a live HTML parser
  // stream, so it parses complete fragments and inserts them at the script's
  // parent (or body). It must not throw: a throw stops the rest of the
  // classic-script bucket.
  write(...args: Array<Idl.TrustedHTML | string>) {
    try {
      const markup = args.join("");
      if (!markup) return;
      if (this._awaitingDoctype) this._applyWrittenDoctype(markup);
      const target = this._resolveWriteInsertionPoint();
      if (!target) return;
      withCustomElementReactions(() => {
        const tmp = this.createElement("div");
        tmp.innerHTML = markup;
        // innerHTML marks its scripts already-started, but written scripts run:
        // pre-ES6 loaders write `<script src>` from inside a script. Marking
        // them lets the insert hook, notified by the insert below, run them.
        const scripts = tmp.querySelectorAll("script");
        for (let i = 0; i < scripts.length; i++) {
          const id = scripts[i]?._id;
          if (typeof id === "number") markWrittenScript(id);
        }
        const inserted: NodeBase[] = [];
        while (tmp.firstChild) {
          const child = tmp.firstChild;
          inserted.push(child);
          target.host.insertBefore(child, target.before);
        }
        // HTML document.write() parses with declarative shadow roots enabled.
        // Run after insertion so a top-level `<template shadowrootmode>` attaches
        // to `target.host` rather than the throwaway `tmp` wrapper.
        let hasTopLevelDsd = false;
        for (const child of inserted) {
          if (child.nodeType !== ELEMENT_NODE) continue;
          const el = child as Element;
          if (el.localName === "template" && el.hasAttribute("shadowrootmode")) {
            hasTopLevelDsd = true;
          } else {
            applyDeclarativeShadowRoots(el);
          }
        }
        if (hasTopLevelDsd && target.host.nodeType === ELEMENT_NODE) {
          applyDeclarativeShadowRoots(target.host as Element);
        }
      });
    } catch {}
  }
  writeln(...args: Array<Idl.TrustedHTML | string>) {
    this.write(args.join("") + "\n");
  }
  open() {
    this._reopened = true;
    this._awaitingDoctype = true;
    this._writtenDoctype = null;
    this._writtenCompatMode = "CSS1Compat";
    if (this._doctype) syntheticParent.delete(this._doctype);
    this._doctype = undefined;
    if (this._doctypeMarker) {
      const marker = this._doctypeMarker;
      try {
        for (const cid of dom.childIds(this._id)) {
          const n = nodeFor(cid);
          if (n && n.nodeType === COMMENT_NODE && n.nodeValue === marker) {
            dom.removeNode(cid);
            break;
          }
        }
      } catch {}
    }
    this._doctypeMarker = null;
    this._writeAnchors.clear();
    return this;
  }
  close() {
    if (!this._reopened) return;
    this._reopened = false;
    this._awaitingDoctype = false;
    getInternalState().documentReopened = true;
  }
  // Armed by open(), consumed by close().
  _reopened = false;
  _awaitingDoctype = false;
  _writtenCompatMode: "CSS1Compat" | "BackCompat" | undefined = undefined;
  // Tracks the fixed `nextSibling` anchor for each active `<script>` calling
  // `document.write()` so sequential writes stay in document order.
  _writeAnchors = new Map<number, NodeBase | null>();

  hasFocus() {
    return true;
  }

  get fonts(): DocumentFontSet {
    if (!this.__fontFaceSet) {
      const faces = new Set<unknown>();
      const fontsReadyHook = ksInternals.fontsReady;
      const fontsInflightHook = ksInternals.fontsInflightCount;
      const fontsReadyPromise = (): Promise<unknown> => {
        if (!fontsReadyHook) return Promise.resolve();
        try {
          return Promise.resolve(fontsReadyHook());
        } catch {
          return Promise.resolve();
        }
      };
      // The faces a font shorthand selects, preferring an exact weight/style match, as
      // `FontFaceSet.check()` does. An empty list means no family was parsed or none matched.
      const facesForFont = (font: string): FontFaceLike[] => {
        const parsed = parseFontShorthand(String(font ?? ""));
        if (!parsed.family) return [];
        const matches: FontFaceLike[] = [];
        for (const face of faces as Set<FontFaceLike>) {
          if (String(face?.family ?? "").toLowerCase() === parsed.family) matches.push(face);
        }
        const exact = matches.filter(
          (face) =>
            normalizeWeight(face.weight) === parsed.weight &&
            normalizeFontStyle(face.style) === parsed.style,
        );
        return exact.length > 0 ? exact : matches;
      };
      const pendingFaces = new Set<object>();
      const completed: object[] = [];
      const failed: object[] = [];
      const emit = (type: string, fontfaces: object[]) => {
        const event = new KsEvent(type);
        Object.defineProperty(event, "fontfaces", { value: Object.freeze(fontfaces) });
        self.dispatchEvent(event);
      };
      const settle = (face: object, list: object[]) => {
        pendingFaces.delete(face);
        if (faces.has(face)) list.push(face);
        if (pendingFaces.size !== 0) return;
        const successes = completed.splice(0);
        const errors = failed.splice(0);
        setTimeout(() => {
          emit("loadingdone", successes);
          if (errors.length) emit("loadingerror", errors);
        }, 0);
      };
      ksInternals.fontStarted = (face, load) => {
        if (!faces.has(face) || pendingFaces.has(face)) return;
        if (!pendingFaces.size) setTimeout(() => emit("loading", []), 0);
        pendingFaces.add(face);
        void load.then(
          () => settle(face, completed),
          () => settle(face, failed),
        );
      };
      const self: DocumentFontSet = new (class extends KsEventTarget {
        get ready() {
          return fontsReadyPromise().then(() => self);
        }
        get status() {
          const n = fontsInflightHook
            ? (() => {
                try {
                  return fontsInflightHook();
                } catch {
                  return 0;
                }
              })()
            : 0;
          return pendingFaces.size || (n | 0) > 0 ? "loading" : "loaded";
        }
        add(f: unknown) {
          faces.add(f);
          return self;
        }
        delete(f: unknown) {
          return faces.delete(f);
        }
        clear() {
          faces.clear();
        }
        has(f: unknown) {
          return faces.has(f);
        }
        get size() {
          return faces.size;
        }
        forEach(cb: (face: unknown, face2: unknown, set: Set<unknown>) => void, thisArg?: unknown) {
          faces.forEach(cb, thisArg);
        }
        load(font: string, text?: string) {
          // Fetch the faces matching `font` and covering `text` (defaulting to " " per CSS Font
          // Loading), then wait for in-flight fonts to settle. A face added with `add()` is not
          // in the document, so start it here; the hook only fetches stylesheet faces. The spec
          // rejects with a NetworkError when a matching face fails to load.
          const pending: Promise<unknown>[] = [];
          for (const face of facesForFont(font)) {
            if (face.status === "loaded" || typeof face.load !== "function") continue;
            try {
              pending.push(face.load());
            } catch (error) {
              pending.push(Promise.reject(error));
            }
          }
          const request = parseFontLoadRequest(font, text);
          const ready = fontsReadyHook
            ? (() => {
                try {
                  return fontsReadyHook(request);
                } catch {
                  return null;
                }
              })()
            : null;
          // Limitation: resolves with every added face, not only the matching ones.
          return Promise.all([...pending, ready || Promise.resolve()]).then(
            () => Array.from(faces),
            (error: unknown) => {
              throw new DOMException(
                `FontFaceSet.load: ${error instanceof Error ? error.message : String(error)}`,
                "NetworkError",
              );
            },
          );
        }
        check(font: string, _text?: string) {
          // A family this set knows is only usable once its matching face has
          // loaded; anything else is assumed available, as a system font is.
          // https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-check
          const matching = facesForFont(font);
          if (matching.length === 0) return true;
          return matching.some((face) => face.status === "loaded");
        }
        [Symbol.iterator]() {
          return faces[Symbol.iterator]();
        }
      })();
      this.__fontFaceSet = self;
    }
    return this.__fontFaceSet;
  }

  // Unsupported editing commands and internal failures return false.
  execCommand(command: string, showUI: boolean = false, value: string = "") {
    try {
      return editingEngine(this).execCommand(String(command), !!showUI, String(value));
    } catch {
      return false;
    }
  }

  queryCommandSupported(command: string) {
    return editingEngine(this).queryCommandSupported(String(command));
  }

  queryCommandEnabled(command: string) {
    try {
      return editingEngine(this).queryCommandEnabled(String(command));
    } catch {
      return false;
    }
  }

  queryCommandState(command: string) {
    try {
      return editingEngine(this).queryCommandState(String(command));
    } catch {
      return false;
    }
  }

  queryCommandValue(command: string) {
    try {
      return editingEngine(this).queryCommandValue(String(command));
    } catch {
      return "";
    }
  }

  queryCommandIndeterm(command: string) {
    try {
      return editingEngine(this).queryCommandIndeterm(String(command));
    } catch {
      return false;
    }
  }

  // The same Selection as window.getSelection().
  getSelection() {
    return getSelection();
  }

  get currentScript() {
    const st = ksState();
    const src = st.currentScriptSrc;
    if (typeof src !== "string") return null;
    if (typeof st.currentScriptNodeId === "number" && st.currentScriptNodeId >= 0) {
      const exact = elementFor(st.currentScriptNodeId);
      if (exact) return exact;
    }
    const bodyKey = st.currentScriptBodyKey;
    if (
      src === "" &&
      typeof bodyKey === "string" &&
      bodyKey.length > CURRENT_SCRIPT_BODY_KEY_MATCH_THRESHOLD
    ) {
      try {
        const scripts = this.querySelectorAll("script");
        for (let i = 0; i < scripts.length; i++) {
          const s = scripts[i];
          if (!s || (s.getAttribute && s.getAttribute("src"))) continue;
          if ((s.textContent || "").includes(bodyKey)) return s;
        }
      } catch {}
    }
    const rawSrc = st.currentScriptRawSrc;
    const matchNode = (node: Element | null | undefined): boolean => {
      if (!node || typeof node.tagName !== "string" || node.tagName.toUpperCase() !== "SCRIPT")
        return false;
      const a = node.getAttribute ? node.getAttribute("src") : null;
      return a != null && (a === rawSrc || a === src);
    };
    const domIndex = st.currentScriptDomIndex;
    try {
      const scripts = this.querySelectorAll("script");
      if (
        typeof domIndex === "number" &&
        domIndex >= 0 &&
        matchNode(scripts && scripts[domIndex])
      ) {
        return scripts[domIndex];
      }
      for (let i = 0; i < scripts.length; i++) {
        if (matchNode(scripts[i])) return scripts[i];
      }
    } catch {}
    // No live node matched. The synthetic node's src attribute is the
    // authored value, as on a real node.
    return getOrMakeSyntheticScript(src, rawSrc);
  }

  elementFromPoint(x: number, y: number): Element | null {
    const raw = rawElementFromPoint(x, y);
    return raw ? retargetToRoot(raw, this) : null;
  }
  elementsFromPoint(x: number, y: number): Element[] {
    return elementsFromPointForRoot(x, y, this);
  }
}

// Document's [Unscopable] ParentNode names, plus the ChildNode names it
// inherits from NodeBase but should not have. Event handler content
// attributes run inside `with(document)`, so a bare `remove` in an
// onclick must not resolve to document.remove.
Object.defineProperty(DocumentImpl.prototype, Symbol.unscopables, {
  value: Object.freeze({
    append: true,
    prepend: true,
    replaceChildren: true,
    // Inherited ChildNode names, see above.
    after: true,
    before: true,
    replaceWith: true,
    remove: true,
  }),
  configurable: true,
  enumerable: false,
  writable: false,
});

// DOMImplementation backs `document.implementation`. The owning Document
// memoizes the instance, so `document.implementation` keeps its identity.
class DOMImplementationCls implements Idl.DOMImplementation {
  readonly #ownerDocument: DocumentImpl | DetachedDocument | ParsedDocument | undefined;
  constructor(ownerDoc?: DocumentImpl | DetachedDocument | ParsedDocument) {
    this.#ownerDocument = ownerDoc;
  }
  hasFeature() {
    return true;
  }
  createHTMLDocument(title?: string): DetachedDocument;
  createHTMLDocument(title?: unknown): DetachedDocument {
    const doc = new DetachedDocument();
    // contentType reports "text/html" instead of the XML default.
    Object.defineProperty(doc, "_isHtml", {
      value: true,
      writable: false,
      enumerable: false,
    });
    const dt = this.createDocumentType("html", "", "");
    // Stamp each node's owner document before it is inserted: insertion asks
    // for `ownerDocument`, which otherwise falls back to a live window that a
    // detached document does not have.
    const owned = <T extends NodeBase>(node: T): T => {
      nodeOwnerDoc.set(node, doc);
      return node;
    };
    const html = owned(createElementInternal("html"));
    const head = owned(createElementInternal("head"));
    // Only an omitted or undefined title skips the <title>. A given title,
    // even "", gets a Text child.
    if (title !== undefined) {
      const titleEl = owned(createElementInternal("title"));
      titleEl.appendChild(owned(createTextNodeInternal(String(title))));
      head.appendChild(titleEl);
    }
    const body = owned(createElementInternal("body"));
    html.appendChild(head);
    html.appendChild(body);
    // Seed the children directly instead of through appendChild's
    // validation; <html> still goes into the wasm host tree.
    doc._host.appendChild(html);
    doc._topChildren.push(dt);
    doc._topChildren.push(html);
    syntheticParent.set(dt, doc);
    nodeOwnerDoc.set(dt, doc);
    // The subtree was created through the page document, so re-stamp
    // every node's ownerDocument.
    function stamp(node: NodeBase | null) {
      if (!node || typeof node !== "object") return;
      nodeOwnerDoc.set(node, doc);
      try {
        const kids = node.childNodes;
        if (kids) for (let i = 0; i < kids.length; i++) stamp(kids[i]);
      } catch {}
    }
    stamp(html);
    return doc;
  }
  createDocument(
    namespace: string | null,
    qualifiedName: string,
    doctype?: Idl.DocumentType | null,
  ): XMLDocument;
  createDocument(namespaceURI: unknown, qualifiedName: unknown, doctype?: unknown): XMLDocument {
    if (arguments.length < 2) {
      throw new TypeError("DOMImplementation.createDocument requires at least 2 arguments");
    }
    // WebIDL nullable DocumentType conversion.
    if (
      doctype !== undefined &&
      doctype !== null &&
      (typeof doctype !== "object" || (doctype as { nodeType?: unknown }).nodeType !== DOCTYPE_NODE)
    ) {
      throw new TypeError(
        "DOMImplementation.createDocument: doctype must be a DocumentType or null",
      );
    }
    const doc = new XMLDocument();
    // Later doc.createElement calls use this namespace; a null or empty
    // namespace means no namespace.
    const requestedNs = namespaceURI == null || namespaceURI === "" ? null : String(namespaceURI);
    Object.defineProperty(doc, "_createElementNs", {
      value: requestedNs,
      writable: false,
      enumerable: false,
    });
    if (doctype != null && typeof doctype === "object") {
      // The check above let only nodeType-10 objects through: a doctype.
      doc._topChildren.push(doctype as DocumentTypeNode);
      syntheticParent.set(doctype, doc);
      nodeOwnerDoc.set(doctype, doc);
    }
    // DOMString?: null and "" create no root element, undefined creates
    // <undefined>.
    const qnameValue = qualifiedName === null ? null : String(qualifiedName);
    if (qnameValue !== null && qnameValue !== "") {
      // createElementNS does its own conversion of the raw namespace.
      const root = createElementNSInternal(namespaceURI as string | null, qnameValue);
      // createDocument always makes an XML document, even in the HTML
      // namespace, so tagName keeps its case.
      xmlOwned.add(root._id);
      fastpathMarkSpecial(root._id);
      // Set the root's owner document before inserting it: insertion asks for
      // `ownerDocument`, which otherwise falls back to a live window that a
      // detached document does not have.
      nodeOwnerDoc.set(root, doc);
      doc._host.appendChild(root);
      doc._topChildren.push(root);
    }
    return doc;
  }
  createDocumentType(qname: string, publicId: string, systemId: string): DocumentTypeNode {
    // https://github.com/whatwg/dom/pull/1079: only NUL, ASCII whitespace and
    // ">" are invalid in a doctype name, and "" is valid.
    const name = String(qname ?? "");
    if (/[\0\t\n\f\r >]/.test(name)) {
      throw new DOMException(
        "createDocumentType: '" + name + "' is not a valid qualified name",
        "InvalidCharacterError",
      );
    }
    const synth: DocumentTypeNode = Object.create(DocumentTypeNode.prototype);
    Object.defineProperty(synth, "_info", {
      value: {
        nodeType: DOCTYPE_NODE,
        nodeName: name,
        localName: "",
        nodeValue: "",
      },
      enumerable: false,
    });
    Object.defineProperty(synth, "_id", {
      value: nextSyntheticId(),
      enumerable: false,
    });
    Object.defineProperty(synth, "name", {
      value: name,
    });
    Object.defineProperty(synth, "publicId", {
      value: String(publicId ?? ""),
    });
    Object.defineProperty(synth, "systemId", {
      value: String(systemId ?? ""),
    });
    // The doctype belongs to the implementation's document, not the page's.
    if (this.#ownerDocument) {
      nodeOwnerDoc.set(synth, this.#ownerDocument);
    }
    return synth;
  }
}

// One shared location getter and setter for every DetachedDocument, as
// WebIDL requires. A detached document has no window, so location is null.
function __ks_detachedDocument_location_get(): null {
  return null;
}
function __ks_detachedDocument_location_set(_v: unknown): void {}

// A live HTMLCollection of the elements in a created document's tree that
// match selector; applets passes null and is always empty.
function hostCollection(doc: DetachedDocument, selector: string | null) {
  return makeHtmlCollection(() => {
    if (selector === null || !doc._host) return [];
    try {
      return Array.from<Element>(doc._host.querySelectorAll(selector));
    } catch {
      return [];
    }
  });
}

// DetachedDocument supplies the Node identity and location that NodeBase does not.
interface DetachedDocument
  extends
    Pick<
      Idl.Document,
      | "nodeType"
      | "nodeName"
      | "location"
      | "modelContext"
      | Extract<keyof Idl.Document, `on${string}`>
      | SharedDocumentMember
    >,
    SharedDocumentTypeGaps {}

class DetachedDocument implements Idl.Document {
  // The constructor defines both as null own properties: a document has no
  // parent and no owner document.
  declare readonly parentNode: null;
  declare readonly ownerDocument: null;
  declare _hostId: number;
  declare _host: Element;
  declare _topChildren: NodeBase[];
  declare _cnList: NodeListCls<NodeBase> | undefined;
  declare _baseUrl: string;
  declare _contentType: string;
  declare _isHtml: boolean;
  declare _implementation: DOMImplementationCls | undefined;
  // The namespace createDocument() was given; null for createHTMLDocument
  // and DOMParser. contentType and the element factories branch on it.
  declare _createElementNs: string | null | undefined;
  // A Document's nodeValue is null and setting it does nothing.
  get nodeValue() {
    return null;
  }
  set nodeValue(_v) {
    /* spec: do nothing */
  }
  // about:blank unless the creator set _baseUrl.
  get URL() {
    return this._baseUrl || "about:blank";
  }
  get documentURI() {
    return this._baseUrl || "about:blank";
  }
  get baseURI() {
    return documentBaseURI(this._baseUrl || "about:blank");
  }
  get characterSet() {
    return "UTF-8";
  }
  get charset() {
    return "UTF-8";
  }
  get inputEncoding() {
    return "UTF-8";
  }
  // A document is a tree root: no parent and no siblings.
  get nextSibling() {
    return null;
  }
  get previousSibling() {
    return null;
  }
  get parentElement() {
    return null;
  }
  // A document is its own root, so it is always connected.
  getRootNode(_options?: Idl.GetRootNodeOptions) {
    return this;
  }
  get isConnected() {
    return true;
  }
  // Text can't sit directly under a document, so normalize each child.
  normalize() {
    for (const child of this._topChildren) {
      if (child && child.nodeType === ELEMENT_NODE) child.normalize();
    }
  }
  constructor() {
    // [LegacyUnforgeable]: an own non-configurable accessor per instance.
    Object.defineProperty(this, "location", {
      get: __ks_detachedDocument_location_get,
      set: __ks_detachedDocument_location_set,
      enumerable: true,
      configurable: false,
    });
    // The host stores real children; _topChildren also exposes the synthetic doctype.
    const hostId = dom.createElement("div");
    Object.defineProperty(this, "_hostId", {
      value: hostId,
      enumerable: false,
    });
    Object.defineProperty(this, "_host", {
      value: mintedNode(hostId, ELEMENT_NODE),
      enumerable: false,
    });
    hostIdToDoc.set(hostId, this);
    fastpathMarkSpecial(hostId);
    Object.defineProperty(this, "nodeType", {
      value: DOCUMENT_NODE,
      enumerable: false,
    });
    Object.defineProperty(this, "nodeName", {
      value: "#document",
      enumerable: false,
    });
    Object.defineProperty(this, "ownerDocument", {
      value: null,
      enumerable: false,
    });
    Object.defineProperty(this, "parentNode", {
      value: null,
      enumerable: false,
    });
    // The spec-visible children, read by childNodes, documentElement and
    // the rest. A synthetic doctype lives only here. The wasm nodes also
    // sit under _host, so _host.querySelector still finds them.
    Object.defineProperty(this, "_topChildren", {
      value: [],
      writable: true,
      enumerable: false,
    });
  }
  get contentType() {
    if (this._isHtml) return "text/html";
    const ns = this._createElementNs;
    if (ns === HTML_NS) return "application/xhtml+xml";
    if (ns === SVG_NS) return "image/svg+xml";
    return "application/xml";
  }
  // Memoized: childNodes must return the same live NodeList every time.
  get childNodes(): NodeListCls<NodeBase> {
    if (!this._cnList) {
      const self = this;
      const list = makeNodeList(() => self._topChildren.slice());
      Object.defineProperty(this, "_cnList", {
        value: list,
        writable: false,
        enumerable: false,
      });
      return list;
    }
    return this._cnList;
  }
  get firstChild() {
    return this._topChildren.length > 0 ? this._topChildren[0] : null;
  }
  get lastChild() {
    const n = this._topChildren.length;
    return n > 0 ? this._topChildren[n - 1] : null;
  }
  get documentElement(): Element | null {
    for (let i = 0; i < this._topChildren.length; i++) {
      const c = this._topChildren[i];
      if (isElementNode(c)) return c;
    }
    return null;
  }
  get doctype(): DocumentTypeNode | null {
    for (let i = 0; i < this._topChildren.length; i++) {
      const c = this._topChildren[i];
      if (isDoctypeNode(c)) return c;
    }
    return null;
  }
  // Validate Document children before the host mutates the shared wasm tree.
  // Steps 4-6 for a Document parent. With isReplace, `child` is ignored in
  // the survey because replaceChild removes it first.
  _validateDocumentPreInsertion(
    node: NodeBase | null,
    child: NodeBase | null,
    op: string,
    isReplace: boolean,
  ): void {
    if (!node) {
      throw new TypeError(op + ": first argument is not a Node");
    }
    const nt = node.nodeType;
    // Step 2: a document has no ancestors, but inserting it into itself
    // still fails.
    if ((node as unknown) === this) {
      throw new DOMException(
        op + ": cannot insert a document into itself",
        "HierarchyRequestError",
      );
    }
    // Step 4: fragment, doctype, element, text, PI or comment.
    const okTypes =
      nt === DOCUMENT_FRAGMENT_NODE ||
      nt === DOCTYPE_NODE ||
      nt === ELEMENT_NODE ||
      nt === TEXT_NODE ||
      nt === PROCESSING_INSTRUCTION_NODE ||
      nt === COMMENT_NODE;
    if (!okTypes) {
      throw new DOMException(
        op + ": node type " + nt + " cannot be inserted",
        "HierarchyRequestError",
      );
    }
    // Step 5: no Text under a Document.
    if (nt === TEXT_NODE) {
      throw new DOMException(
        op + ": cannot insert a Text node directly under a document",
        "HierarchyRequestError",
      );
    }
    // Step 6 also keeps the doctype before the document element.
    const top = this._topChildren;
    // The existing element and doctype children, ignoring `child` on replace.
    let elementChild: NodeBase | null = null;
    let doctypeChild: NodeBase | null = null;
    for (let i = 0; i < top.length; i++) {
      const c = top[i];
      if (isReplace && c === child) continue;
      if (c.nodeType === ELEMENT_NODE && !elementChild) elementChild = c;
      if (c.nodeType === DOCTYPE_NODE && !doctypeChild) doctypeChild = c;
    }
    // A null child (append) sits past the end.
    const childIdx = child == null ? top.length : top.indexOf(child);
    function elementBeforeChildPosition() {
      for (let i = 0; i < childIdx; i++) {
        const c = top[i];
        if (isReplace && c === child) continue;
        if (c.nodeType === ELEMENT_NODE) return true;
      }
      return false;
    }
    function doctypeAfterChildPosition() {
      for (let i = childIdx + 1; i < top.length; i++) {
        const c = top[i];
        if (isReplace && c === child) continue;
        if (c.nodeType === DOCTYPE_NODE) return true;
      }
      return false;
    }
    if (nt === DOCUMENT_FRAGMENT_NODE) {
      let elemCount = 0;
      let hasText = false;
      for (let i = 0; i < node.childNodes.length; i++) {
        const c = node.childNodes[i];
        if (c.nodeType === ELEMENT_NODE) elemCount++;
        else if (c.nodeType === TEXT_NODE) hasText = true;
      }
      if (elemCount > 1 || hasText) {
        throw new DOMException(
          op + ": DocumentFragment has multiple elements or contains text",
          "HierarchyRequestError",
        );
      }
      if (elemCount === 1) {
        if (elementChild) {
          throw new DOMException(
            op + ": document already has a document element",
            "HierarchyRequestError",
          );
        }
        if (child != null && !isReplace) {
          if (child.nodeType === DOCTYPE_NODE) {
            throw new DOMException(
              op + ": cannot insert an element before the doctype",
              "HierarchyRequestError",
            );
          }
          if (doctypeAfterChildPosition()) {
            throw new DOMException(
              op + ": cannot insert an element before an existing doctype",
              "HierarchyRequestError",
            );
          }
        }
      }
      return;
    }
    if (nt === ELEMENT_NODE) {
      if (elementChild) {
        throw new DOMException(
          op + ": document already has a document element",
          "HierarchyRequestError",
        );
      }
      if (child != null && !isReplace) {
        if (child.nodeType === DOCTYPE_NODE) {
          throw new DOMException(
            op + ": cannot insert an element before the doctype",
            "HierarchyRequestError",
          );
        }
        if (doctypeAfterChildPosition()) {
          throw new DOMException(
            op + ": cannot insert an element before an existing doctype",
            "HierarchyRequestError",
          );
        }
      }
      return;
    }
    if (nt === DOCTYPE_NODE) {
      if (doctypeChild) {
        throw new DOMException(op + ": document already has a doctype", "HierarchyRequestError");
      }
      if (child != null) {
        if (elementBeforeChildPosition()) {
          throw new DOMException(
            op + ": cannot insert a doctype after the document element",
            "HierarchyRequestError",
          );
        }
      } else if (elementChild) {
        // Appending would put the doctype after the element.
        throw new DOMException(
          op + ": cannot append a doctype after the document element",
          "HierarchyRequestError",
        );
      }
      return;
    }
  }
  // The host child to insert before so host order matches _topChildren:
  // the next wasm-backed node from refIndex on, or null to append.
  _hostAnchorForInsertion(refIndex: number): NodeBase | null {
    const top = this._topChildren;
    for (let i = refIndex; i < top.length; i++) {
      const c = top[i];
      // Synthetic doctypes are not in the host tree.
      if (c && c.nodeType !== DOCTYPE_NODE && typeof c._id === "number" && c._id >= 0) {
        return c;
      }
    }
    return null;
  }
  appendChild(node: NodeBase) {
    if (node && node.nodeType === DOCUMENT_FRAGMENT_NODE) {
      // Validate the fragment as a whole, then move each child.
      this._validateDocumentPreInsertion(node, null, "appendChild", false);
      const kids = Array.from<NodeBase>(node.childNodes);
      for (const k of kids) this._appendOne(k);
      return node;
    }
    this._validateDocumentPreInsertion(node, null, "appendChild", false);
    this._appendOne(node);
    return node;
  }
  _appendOne(node: NodeBase): void {
    const curParent = node.parentNode;
    if (curParent && curParent !== this) {
      try {
        curParent.removeChild(node);
      } catch {}
    } else if (curParent === this) {
      // Re-appending a child moves it to the end.
      const idx = this._topChildren.indexOf(node);
      if (idx >= 0) {
        rangeBeforeRemove(this, idx, node);
        this._topChildren.splice(idx, 1);
      }
    }
    adoptSubtree(this, node);
    // A doctype has no wasm parent, so syntheticParent gives it one.
    if (node.nodeType === DOCTYPE_NODE) {
      syntheticParent.set(node, this);
      this._topChildren.push(node);
      // No wasm op ran, so bump the seq that childNodes caches on.
      bumpMutationSeq();
    } else {
      this._host.appendChild(node);
      this._topChildren.push(node);
    }
  }
  insertBefore(node: NodeBase, ref: NodeBase | null) {
    // WebIDL: insertBefore(Node, Node?). Two args required.
    if (arguments.length < 2) {
      throw new TypeError(
        "insertBefore: 2 arguments required, but only " + arguments.length + " present",
      );
    }
    // The reference must be a Node or null.
    if (ref != null && (typeof ref !== "object" || typeof ref.nodeType !== "number")) {
      throw new TypeError("insertBefore: reference is not a Node");
    }
    if (node == null || typeof node !== "object" || typeof node.nodeType !== "number") {
      throw new TypeError("insertBefore: first argument is not a Node");
    }
    // Step 3's NotFoundError comes before the hierarchy checks of steps 4-6.
    if (ref != null && this._topChildren.indexOf(ref) < 0) {
      throw new DOMException(
        "insertBefore: reference child is not a child of this document",
        "NotFoundError",
      );
    }
    if (node.nodeType === DOCUMENT_FRAGMENT_NODE) {
      this._validateDocumentPreInsertion(node, ref, "insertBefore", false);
      const kids = Array.from<NodeBase>(node.childNodes);
      // Compute insertion index at validation time so subsequent
      // splices stay anchored to the original ref position.
      let insertIdx = ref == null ? this._topChildren.length : this._topChildren.indexOf(ref);
      for (const k of kids) {
        this._insertOneAtIndex(k, insertIdx);
        insertIdx++;
      }
      return node;
    }
    this._validateDocumentPreInsertion(node, ref, "insertBefore", false);
    let insertIdx = ref == null ? this._topChildren.length : this._topChildren.indexOf(ref);
    this._insertOneAtIndex(node, insertIdx);
    return node;
  }
  _insertOneAtIndex(node: NodeBase, idx: number): void {
    const curParent = node.parentNode;
    if (curParent && curParent !== this) {
      try {
        curParent.removeChild(node);
      } catch {}
    } else if (curParent === this) {
      const existing = this._topChildren.indexOf(node);
      if (existing >= 0) {
        rangeBeforeRemove(this, existing, node);
        this._topChildren.splice(existing, 1);
        if (existing < idx) idx--;
      }
    }
    adoptSubtree(this, node);
    // A doctype has no wasm parent, so syntheticParent gives it one.
    if (node.nodeType === DOCTYPE_NODE) {
      this._topChildren.splice(idx, 0, node);
      syntheticParent.set(node, this);
    } else {
      this._topChildren.splice(idx, 0, node);
      const hostAnchor = this._hostAnchorForInsertion(idx + 1);
      if (hostAnchor) {
        this._host.insertBefore(node, hostAnchor);
      } else {
        this._host.appendChild(node);
      }
    }
    // Live range boundaries after idx shift right by one.
    rangeAfterInsert(this, idx, 1);
  }
  removeChild(node: NodeBase) {
    if (node == null) {
      throw new TypeError("removeChild: argument is not a Node");
    }
    const idx = this._topChildren.indexOf(node);
    if (idx < 0) {
      throw new DOMException("removeChild: node is not a child of this document", "NotFoundError");
    }
    rangeBeforeRemove(this, idx, node);
    this._topChildren.splice(idx, 1);
    // A synthetic doctype removal runs no wasm op, so bump the seq here.
    bumpMutationSeq();
    if (node.nodeType === DOCTYPE_NODE) {
      syntheticParent.delete(node);
    } else {
      try {
        this._host.removeChild(node);
      } catch {}
    }
    return node;
  }
  replaceChild(newNode: NodeBase, oldNode: NodeBase) {
    if (oldNode == null || this._topChildren.indexOf(oldNode) < 0) {
      throw new DOMException(
        "replaceChild: old child is not a child of this document",
        "NotFoundError",
      );
    }
    if (newNode && newNode.nodeType === DOCUMENT_FRAGMENT_NODE) {
      this._validateDocumentPreInsertion(newNode, oldNode, "replaceChild", true);
    } else {
      this._validateDocumentPreInsertion(newNode, oldNode, "replaceChild", true);
    }
    if (newNode === oldNode) return oldNode;
    const oldIdx = this._topChildren.indexOf(oldNode);
    rangeBeforeRemove(this, oldIdx, oldNode);
    this._topChildren.splice(oldIdx, 1);
    if (oldNode.nodeType !== DOCTYPE_NODE) {
      try {
        this._host.removeChild(oldNode);
      } catch {}
    }
    if (newNode.nodeType === DOCUMENT_FRAGMENT_NODE) {
      const kids = Array.from<NodeBase>(newNode.childNodes);
      let insertIdx = oldIdx;
      for (const k of kids) {
        this._insertOneAtIndex(k, insertIdx);
        insertIdx++;
      }
    } else {
      this._insertOneAtIndex(newNode, oldIdx);
    }
    return oldNode;
  }
  // Document children may contain one Element and one DocumentType, with
  // the Element first; Text children are forbidden. Validate before the
  // host converts string arguments, then mirror accepted nodes into
  // _topChildren because childNodes reads that list.
  append(...nodes: Array<NodeBase | string>) {
    assertDocumentInsertAllowed(this, nodes, "append", /*atFront*/ false);
    this._host.append(...nodes);
    // assertDocumentInsertAllowed rejected any string (a Text child).
    for (const n of nodes) if (typeof n !== "string") this._topChildren.push(n);
  }
  prepend(...nodes: Array<NodeBase | string>) {
    assertDocumentInsertAllowed(this, nodes, "prepend", /*atFront*/ true);
    this._host.prepend(...nodes);
    for (let i = nodes.length - 1; i >= 0; i--) {
      const n = nodes[i];
      if (typeof n !== "string") this._topChildren.unshift(n);
    }
  }
  replaceChildren(...nodes: Array<NodeBase | string>) {
    // Validate against the current children before removing them, as
    // required by the ensure-pre-insertion-validity steps.
    assertDocumentInsertAllowed(
      this,
      nodes,
      "replaceChildren",
      /*atFront*/ false,
      /*ignoreExisting*/ false,
    );
    this._host.replaceChildren(...nodes);
    this._topChildren.length = 0;
    for (const n of nodes) if (typeof n !== "string") this._topChildren.push(n);
  }
  // DetachedDocument does not extend NodeBase, so it defines the Node
  // identity, comparison and namespace methods itself.
  isSameNode(other: Idl.Node | null) {
    if (!other) return false;
    return this === other;
  }
  compareDocumentPosition(other: Idl.Node) {
    return compareDocumentPosition(this, other);
  }
  // Adoption targets this detached document rather than the live page Document.
  adoptNode(node: NodeBase) {
    if (node == null || typeof node !== "object") {
      throw new TypeError("adoptNode: argument must be a Node");
    }
    if (node.nodeType === DOCUMENT_NODE) {
      throw new DOMException("adoptNode: cannot adopt a Document", "NotSupportedError");
    }
    // Adopting a shadow root is a HierarchyRequestError.
    if (isShadowRootNode(node)) {
      throw new DOMException("adoptNode: cannot adopt a ShadowRoot", "HierarchyRequestError");
    }
    if (node instanceof AttrCls && node._ownerElement) {
      node._ownerElement.removeAttributeNode(node);
    } else {
      const parent = node.parentNode;
      if (parent) {
        try {
          parent.removeChild(node);
        } catch {}
      }
    }
    adoptSubtree(this, node);
    return node;
  }
  // A Document delegates namespace lookup to its documentElement.
  lookupNamespaceURI(prefix: string | null) {
    const root = this.documentElement;
    return root ? root.lookupNamespaceURI(prefix) : null;
  }
  lookupPrefix(namespace: string | null) {
    const root = this.documentElement;
    return root ? root.lookupPrefix(namespace) : null;
  }
  isDefaultNamespace(namespace: string | null) {
    const ns = namespace === "" ? null : namespace;
    return this.lookupNamespaceURI(null) === ns;
  }
  isEqualNode(other: Idl.Node | null) {
    if (!other || other.nodeType !== DOCUMENT_NODE) return false;
    // Documents compare by children only, not by URL or other metadata.
    const a = this.childNodes;
    const b = other.childNodes;
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      const ai = a[i],
        bi = b[i];
      if (!ai || !bi) return ai === bi;
      if (typeof ai.isEqualNode !== "function") return false;
      if (!ai.isEqualNode(bi)) return false;
    }
    return true;
  }
  cloneNode(deep?: boolean): DetachedDocument {
    const c = new DetachedDocument();
    // cloneNode copies the node's interfaces, so an XMLDocument clone is an
    // XMLDocument and its element factories keep the source's namespace.
    if (XMLDocument.prototype.isPrototypeOf(this)) {
      Object.setPrototypeOf(c, XMLDocument.prototype);
    }
    if (this._isHtml) {
      Object.defineProperty(c, "_isHtml", {
        value: true,
        enumerable: false,
      });
    }
    if (this._createElementNs !== undefined) {
      Object.defineProperty(c, "_createElementNs", {
        value: this._createElementNs,
        writable: false,
        enumerable: false,
      });
    }
    if (this._contentType) {
      Object.defineProperty(c, "_contentType", {
        value: this._contentType,
        enumerable: false,
      });
    }
    if (this._baseUrl) {
      Object.defineProperty(c, "_baseUrl", {
        value: this._baseUrl,
        enumerable: false,
      });
    }
    // The clone keeps the creator's element mode: an HTML document clones to
    // an HTML document, and an XML document keeps createDocument's namespace.
    if (this._isHtml) {
      Object.defineProperty(c, "_isHtml", {
        value: true,
        enumerable: false,
      });
    }
    if (this._createElementNs !== undefined) {
      Object.defineProperty(c, "_createElementNs", {
        value: this._createElementNs,
        enumerable: false,
      });
    }
    if (deep) {
      for (const child of this.childNodes) {
        if (child && typeof child.cloneNode === "function") {
          c.append(cloneWrapper(child, true));
        }
      }
    }
    return c;
  }
  // Inclusive descendant check. The document itself is not in the host's
  // parent chain, so self needs its own check.
  contains(other: Idl.Node | null) {
    if (other === this) return true;
    if (other == null) return false;
    // A synthetic doctype is not in the wasm parent chain.
    if (this._topChildren && (this._topChildren as readonly unknown[]).indexOf(other) >= 0) {
      return true;
    }
    // Wasm-backed descendants reach _hostId through their parent chain.
    const otherId = (other as { _id?: unknown })._id;
    if (typeof otherId !== "number") return false;
    try {
      if (otherId === this._hostId) return true;
      let cur = otherId;
      let safety = 0;
      while (safety < MAX_NODE_ANCESTOR_HOPS) {
        let p;
        try {
          p = dom.parentId(cur);
        } catch {
          return false;
        }
        if (p < 0 || p === cur) return false;
        if (p === this._hostId) return true;
        cur = p;
        safety++;
      }
    } catch {}
    return false;
  }
  hasChildNodes() {
    return this._host.hasChildNodes();
  }
  // The wasm DOM is one tree, so the factories create nodes through the
  // live document, then stamp this document as their owner.
  createElement(localName: string, options?: string | Idl.ElementCreationOptions): Element;
  createElement(tagName: string) {
    // DOM §4.5: `createElement` uses the HTML namespace only for HTML documents
    // or XHTML (`application/xhtml+xml`); XML documents (including `new Document()`)
    // create plain `Element` nodes with `namespaceURI === null` and preserved case.
    // https://dom.spec.whatwg.org/#dom-document-createelement
    if (!this._isHtml) {
      const t = String(tagName);
      if (t.length === 0 || !isValidXmlName(t)) {
        throw new DOMException(
          "createElement: '" + t + "' is not a valid Name",
          "InvalidCharacterError",
        );
      }
      const ns = this._createElementNs === HTML_NS ? HTML_NS : null;
      let el: Element;
      if (ns === HTML_NS) {
        el = createElementInternal(t);
        elemNs.set(el._id, {
          qname: t,
          ns,
          viaNS: false,
        });
      } else {
        const id = dom.createElementNS("", t);
        elemNs.set(id, {
          qname: t,
          ns: null,
          viaNS: false,
        });
        el = mintedNode(id, ELEMENT_NODE);
      }
      elementOwnerIsHtml.set(el._id, false);
      xmlOwned.add(el._id);
      fastpathMarkSpecial(el._id);
      nodeOwnerDoc.set(el, this);
      return el;
    }
    const el = createElementInternal(tagName);
    nodeOwnerDoc.set(el, this);
    return el;
  }
  createElementNS(
    namespace: string | null,
    qualifiedName: string,
    options?: string | Idl.ElementCreationOptions,
  ): Element;
  createElementNS(ns: string | null, qname: string) {
    const el = createElementNSInternal(ns, qname);
    if (!this._isHtml) {
      elementOwnerIsHtml.set(el._id, false);
      xmlOwned.add(el._id);
      fastpathMarkSpecial(el._id);
    }
    nodeOwnerDoc.set(el, this);
    return el;
  }
  createTextNode(data: string) {
    // Preserve DOMString conversion: null and undefined become
    // their string forms.
    const node = createTextNodeInternal(data == null ? String(data) : data);
    nodeOwnerDoc.set(node, this);
    return node;
  }
  createComment(data: string) {
    // Preserve DOMString conversion for null and undefined.
    const node = createCommentInternal(data == null ? String(data) : data);
    nodeOwnerDoc.set(node, this);
    return node;
  }
  createDocumentFragment() {
    const frag = createDocumentFragmentInternal();
    nodeOwnerDoc.set(frag, this);
    return frag;
  }
  // Only HTML documents lowercase attribute names; XML documents
  // preserve their case.
  createAttribute(name: string) {
    const nm = String(name == null ? String(name) : name);
    validateAttrName(nm);
    const finalName = this._isHtml ? nm.replace(/[A-Z]/g, (c) => c.toLowerCase()) : nm;
    const attr: AttrCls = Object.create(AttrCls.prototype);
    attr._name = finalName;
    attr._value = "";
    attr._nodeValue = "";
    attr._textContent = "";
    attr._namespaceURI = null;
    attr._prefix = null;
    attr._localName = finalName;
    attr._ownerElement = null;
    stampOwnerDocument(attr, this);
    return attr;
  }
  // Traversal state is only the root, so the live document's factories work.
  createTreeWalker(root: Idl.Node, whatToShow?: number, filter?: Idl.NodeFilter | null) {
    return liveDocument().createTreeWalker(root, whatToShow, filter);
  }
  createNodeIterator(root: Idl.Node, whatToShow?: number, filter?: Idl.NodeFilter | null) {
    return liveDocument().createNodeIterator(root, whatToShow, filter);
  }
  // Limitation: a CDATA section is a Text node stamped with nodeType 4.
  createCDATASection(data: string): Idl.CDATASection {
    // https://dom.spec.whatwg.org/#dom-document-createcdatasection
    if (this._isHtml) {
      throw new DOMException(
        "Failed to execute 'createCDATASection' on 'Document': This operation is not supported for HTML documents.",
        "NotSupportedError",
      );
    }
    // WebIDL DOMString conversion preserves "null" and "undefined".
    const str = String(data);
    if (str.includes("]]>")) {
      throw new DOMException(
        "createCDATASection: data must not contain ']]>'",
        "InvalidCharacterError",
      );
    }
    const t = createTextNodeInternal(str);
    Object.defineProperty(t, "nodeType", { value: 4, enumerable: false });
    Object.defineProperty(t, "nodeName", {
      value: "#cdata-section",
      enumerable: false,
    });
    nodeOwnerDoc.set(t, this);
    return t;
  }
  // Limitation: a PI is a Text node stamped with nodeType 7 and target.
  createProcessingInstruction(target: string, data: string): TextNode & Idl.ProcessingInstruction {
    validatePIArgs(target, data);
    const t = createTextNodeInternal(String(data ?? ""));
    Object.defineProperty(t, "nodeType", { value: 7, enumerable: false });
    Object.defineProperty(t, "nodeName", {
      value: String(target ?? ""),
      enumerable: false,
    });
    Object.defineProperty(t, "target", {
      value: String(target ?? ""),
    });
    // Mark id as a PI so Element.textContent skips its data.
    if (t && t._id != null && t._id >= 0) stampedPiIds.add(t._id);
    nodeOwnerDoc.set(t, this);
    // The stamps above make the text node a processing instruction.
    return t as TextNode & Idl.ProcessingInstruction;
  }
  // Queries scope to this document's tree by running on the host.
  getElementsByTagName(name: string) {
    return this._host.getElementsByTagName(name);
  }
  getElementsByTagNameNS(ns: string | null, localName: string) {
    return this._host.getElementsByTagNameNS(ns, localName);
  }
  getElementsByClassName(name: string) {
    return this._host.getElementsByClassName(name);
  }
  // A subtree query, O(N): blitz's id map covers the whole wasm tree.
  getElementById(id: string) {
    if (typeof id !== "string" || !id) return null;
    try {
      return this._host.querySelector("#" + cssEscape(id));
    } catch {
      return null;
    }
  }
  querySelector(selector: string) {
    return this._host.querySelector(selector);
  }
  querySelectorAll(selector: string) {
    return this._host.querySelectorAll(selector);
  }
  // EventTarget, keyed on the host id. WebIDL requires type and callback.
  addEventListener(
    type: string,
    listener: Idl.EventListener | null,
    options?: Idl.AddEventListenerOptions | boolean,
  ) {
    if (arguments.length < 2) {
      throw new TypeError(
        "Failed to execute 'addEventListener' on 'EventTarget': 2 arguments required, but only " +
          arguments.length +
          " present.",
      );
    }
    addListener(this._hostId, type, listener, options);
  }
  removeEventListener(
    type: string,
    listener: Idl.EventListener | null,
    options?: Idl.EventListenerOptions | boolean,
  ) {
    if (arguments.length < 2) {
      throw new TypeError(
        "Failed to execute 'removeEventListener' on 'EventTarget': 2 arguments required, but only " +
          arguments.length +
          " present.",
      );
    }
    removeListener(this._hostId, type, listener, options);
  }
  dispatchEvent(event: Idl.Event) {
    return dispatchOnKey(() => this._hostId, event);
  }
  // The first <head> under documentElement, or null.
  get head(): Element | null {
    const root = this.documentElement;
    if (!root) return null;
    try {
      const h = root.querySelector ? root.querySelector("head") : null;
      if (h) return h;
    } catch {}
    return null;
  }
  // The first <body> under documentElement, or null.
  get body(): Element | null {
    const root = this.documentElement;
    if (!root) return null;
    try {
      const body = root.querySelector ? root.querySelector("body") : null;
      if (body) return body;
    } catch {}
    return null;
  }
  // The first <title>'s text with whitespace collapsed, or "".
  get title() {
    const root = this.documentElement;
    if (!root) return "";
    try {
      const t = root.querySelector ? root.querySelector("title") : null;
      if (t) return (t.textContent || "").replace(/[\s]+/g, " ").trim();
    } catch {}
    return "";
  }
  set title(v) {
    const root = this.documentElement;
    if (!root) return;
    let t: Element | null = null;
    try {
      t = root.querySelector ? root.querySelector("title") : null;
    } catch {}
    if (!t) {
      // No <title>: create one in <head>, or in documentElement without one.
      try {
        t = this.createElement("title");
        let head: Element | null = null;
        try {
          head = root.querySelector ? root.querySelector("head") : null;
        } catch {}
        (head || root).appendChild(t);
      } catch {}
    }
    if (t) t.textContent = v == null ? "" : String(v);
  }
  // The live document is a DocumentImpl, so `document instanceof Document`
  // needs this: anything with nodeType 9 counts.
  static [Symbol.hasInstance](v: unknown): boolean {
    return !!v && (v as { nodeType?: unknown }).nodeType === DOCUMENT_NODE;
  }
  // Limitation: stubs. The parser operations throw and the editing
  // commands report unsupported.
  write(): never {
    throw notSupported("document.write");
  }
  writeln(): never {
    throw notSupported("document.writeln");
  }
  open(): never {
    throw notSupported("document.open");
  }
  close() {
    /* no-op */
  }
  execCommand(_command: string, _showUI?: boolean, _value?: string) {
    return false;
  }
  queryCommandSupported(_command: string) {
    return false;
  }
  queryCommandEnabled(_command: string) {
    return false;
  }
  queryCommandState(_command: string) {
    return false;
  }
  queryCommandValue(_command: string) {
    return "";
  }
  queryCommandIndeterm(_command: string) {
    return false;
  }
  getElementsByName(name: string): Idl.NodeList | [] {
    const t = String(name);
    if (this._host && typeof this._host.querySelectorAll === "function") {
      try {
        return this._host.querySelectorAll(`[name=${cssString(t)}]`);
      } catch {
        /* fall through */
      }
    }
    return [];
  }
  // A created document never loads.
  get readyState(): Idl.DocumentReadyState {
    return "complete";
  }
  // Defaults for members that mean nothing without a browsing context.
  get referrer(): string {
    return "";
  }
  get pictureInPictureEnabled(): boolean {
    return false;
  }
  get pictureInPictureElement(): null {
    return null;
  }
  get pointerLockElement(): null {
    return null;
  }
  get activeElement(): null {
    return null;
  }
  get currentScript(): null {
    return null;
  }
  get cookie(): string {
    return "";
  }
  set cookie(_v) {}
  get images(): Idl.HTMLCollection {
    return hostCollection(this, "img");
  }
  get links(): Idl.HTMLCollection {
    return hostCollection(this, "a[href], area[href]");
  }
  get forms(): Idl.HTMLCollection {
    return hostCollection(this, "form");
  }
  get scripts(): Idl.HTMLCollection {
    return hostCollection(this, "script");
  }
  get embeds(): Idl.HTMLCollection {
    return hostCollection(this, "embed");
  }
  get applets(): Idl.HTMLCollection {
    return hostCollection(this, null);
  }
  get anchors(): Idl.HTMLCollection {
    return hostCollection(this, "a[name]");
  }
  get all(): Idl.NodeList | [] {
    if (!this._host) return [];
    try {
      return this._host.querySelectorAll("*");
    } catch {
      return [];
    }
  }
  get styleSheets(): Idl.CSSStyleSheet[] {
    return [];
  }
  get adoptedStyleSheets(): Idl.CSSStyleSheet[] {
    return [];
  }
  set adoptedStyleSheets(_v) {}
  getSelection(): null {
    return null;
  }
  hasFocus(): boolean {
    return false;
  }
  exitPictureInPicture(): Promise<void> {
    return Promise.resolve();
  }
  exitPointerLock(): void {}
}
// On* handler IDL attributes for DetachedDocument.prototype are
// installed by index.ts via installIdlHandlersOn (shared installer).

// The members the live document (DocumentImpl) and created documents
// (DetachedDocument) implement the same way. They are defined once here and
// installed on both prototypes, so the two can't drift apart.
type SharedDocumentMember =
  | "compatMode"
  | "designMode"
  | "domain"
  | "fullscreenElement"
  | "fullscreenEnabled"
  | "hidden"
  | "implementation"
  | "plugins"
  | "scrollingElement"
  | "textContent"
  | "visibilityState"
  | "captureEvents"
  | "releaseEvents"
  | "clear"
  | "exitFullscreen"
  | "createAttributeNS"
  | "createExpression"
  | "createNSResolver"
  | "createRange"
  | "evaluate"
  | "lastModified"
  | "fgColor"
  | "linkColor"
  | "vlinkColor"
  | "alinkColor"
  | "bgColor"
  | "dir";
// The shared members idl/type-gaps.json leaves out of Idl.Document.
interface SharedDocumentTypeGaps {
  createEvent(interfaceName: string): KsEvent | KsBeforeUnloadEvent;
}
function bodyColor(body: Element | null, attribute: string): string {
  return body ? body.getAttribute(attribute) || "" : "";
}
function setBodyColor(body: Element | null, attribute: string, value: string | null): void {
  if (body) body.setAttribute(attribute, value === null ? "" : String(value));
}
const sharedDocumentMembers: Pick<Idl.Document, SharedDocumentMember> &
  SharedDocumentTypeGaps &
  ThisType<DocumentImpl | DetachedDocument> = {
  get compatMode() {
    // Only the live document knows the parser's mode; created documents are
    // always no-quirks.
    if (this === liveDocument()) {
      const live = this as DocumentImpl;
      if (live._writtenCompatMode !== undefined) return live._writtenCompatMode;
      if (opts?.compatMode === "BackCompat") return "BackCompat";
    }
    return "CSS1Compat";
  },
  // The response's Last-Modified header isn't kept, so this is the current
  // time, in the spec's format.
  get lastModified() {
    return formatLastModified(new Date());
  },
  // The legacy colors reflect the body's text, link, vlink, alink and
  // bgcolor attributes, with null as "". Without a body they read "" and
  // ignore writes.
  get fgColor() {
    return bodyColor(this.body, "text");
  },
  set fgColor(v: string) {
    setBodyColor(this.body, "text", v);
  },
  get linkColor() {
    return bodyColor(this.body, "link");
  },
  set linkColor(v: string) {
    setBodyColor(this.body, "link", v);
  },
  get vlinkColor() {
    return bodyColor(this.body, "vlink");
  },
  set vlinkColor(v: string) {
    setBodyColor(this.body, "vlink", v);
  },
  get alinkColor() {
    return bodyColor(this.body, "alink");
  },
  set alinkColor(v: string) {
    setBodyColor(this.body, "alink", v);
  },
  get bgColor() {
    return bodyColor(this.body, "bgcolor");
  },
  set bgColor(v: string) {
    setBodyColor(this.body, "bgcolor", v);
  },
  // Editing a whole document is not supported, so designMode stays "off".
  get designMode() {
    return "off";
  },
  set designMode(_v: string) {},
  // The URL's host. github's Turbo cookie helpers throw when this is null.
  // The setter is a deprecated no-op.
  get domain() {
    try {
      const u = this._baseUrl;
      if (!u) return "";
      return new URL(u).hostname;
    } catch {
      return "";
    }
  },
  set domain(_v: string) {},
  // Nothing is ever fullscreen.
  get fullscreenEnabled() {
    return false;
  },
  get fullscreenElement() {
    return null;
  },
  exitFullscreen() {
    return Promise.resolve();
  },
  // There are no background tabs in a session, so the document is visible.
  get hidden() {
    return false;
  },
  get visibilityState(): Idl.DocumentVisibilityState {
    return "visible";
  },
  // One DOMImplementation per document, memoized on first read.
  get implementation() {
    let impl = this._implementation;
    if (!impl) {
      impl = new DOMImplementationCls(this);
      Object.defineProperty(this, "_implementation", {
        value: impl,
        writable: false,
        enumerable: false,
      });
    }
    return impl;
  },
  get plugins() {
    return this.embeds;
  },
  // The root element scrolls the viewport (see Element's scrollTop).
  get scrollingElement() {
    return this.documentElement;
  },
  // A document's textContent is null and setting it does nothing.
  get textContent() {
    return null;
  },
  set textContent(_v: string | null) {},
  // Legacy no-ops.
  clear() {},
  captureEvents() {},
  releaseEvents() {},
  createAttributeNS(namespaceURI: string | null, qualifiedName: string) {
    const ns = namespaceURI ? String(namespaceURI) : null;
    const qn = String(qualifiedName ?? "");
    validateAttrName(qn);
    // The NamespaceError checks setAttributeNS also makes.
    const colon = qn.indexOf(":");
    const prefix = colon >= 0 ? qn.slice(0, colon) : null;
    const local = colon >= 0 ? qn.slice(colon + 1) : qn;
    if (prefix && !ns) {
      throw new DOMException("createAttributeNS: prefix without namespace", "NamespaceError");
    }
    if (prefix === "xml" && ns !== XML_NS) {
      throw new DOMException(
        "createAttributeNS: xml prefix requires XML namespace",
        "NamespaceError",
      );
    }
    const isXmlnsNs = ns === XMLNS_NS;
    if ((qn === "xmlns" || prefix === "xmlns") !== isXmlnsNs) {
      throw new DOMException("createAttributeNS: xmlns qname/prefix mismatch", "NamespaceError");
    }
    const attr: AttrCls = Object.create(AttrCls.prototype);
    attr._name = qn;
    attr._value = "";
    attr._nodeValue = "";
    attr._textContent = "";
    attr._namespaceURI = ns;
    attr._prefix = prefix;
    attr._localName = local;
    attr._ownerElement = null;
    stampOwnerDocument(attr, this);
    return attr;
  },
  // XPathEvaluatorBase (DOM §8). Maps' startup reads its preload link
  // through document.evaluate.
  evaluate(
    expression: string,
    contextNode: Idl.Node,
    resolver: Idl.XPathNSResolver | null = null,
    type = 0,
    result: Idl.XPathResult | null = null,
  ) {
    return evaluateXPath(expression, contextNode, resolver, type, result);
  },
  createExpression(expression: string, resolver: Idl.XPathNSResolver | null = null) {
    return createExpression(expression, resolver);
  },
  createNSResolver(nodeResolver: Idl.Node) {
    return nodeResolver;
  },
  // A live Range at (document, 0).
  createRange() {
    return new RangeImpl(this);
  },
  // dir reflects the root element's dir; a non-HTML root has none.
  get dir() {
    const el = this.documentElement;
    if (!el) return "";
    // Every element wrapper is an HTMLElement, which has dir.
    const dir: unknown = Reflect.get(el, "dir");
    return typeof dir === "string" ? dir : "";
  },
  set dir(value: string) {
    const el = this.documentElement;
    if (el) Reflect.set(el, "dir", value);
  },
  // The legacy event factory: an uninitialized event of the interface the
  // name maps to, matched case-insensitively. An unknown name throws
  // NotSupportedError.
  createEvent(interfaceName: string): KsEvent | KsBeforeUnloadEvent {
    const name = String(interfaceName ?? "").toLowerCase();
    let ev: KsEvent | KsBeforeUnloadEvent;
    switch (name) {
      case "event":
      case "events":
      case "htmlevents":
      case "svgevents":
        ev = new KsEvent("");
        break;
      case "customevent":
        ev = new KsCustomEvent("");
        break;
      case "mouseevent":
      case "mouseevents":
        ev = new KsMouseEvent("");
        break;
      case "keyboardevent":
        ev = new KsKeyboardEvent("");
        break;
      case "uievent":
      case "uievents":
        ev = new KsUIEvent("");
        break;
      case "focusevent":
        ev = new KsFocusEvent("");
        break;
      case "compositionevent":
        ev = new KsCompositionEvent("");
        break;
      // The legacy interface names map to their own subclass, per the
      // spec's createEvent table.
      case "beforeunloadevent":
        ev = new KsBeforeUnloadEvent("");
        break;
      case "devicemotionevent":
        ev = new KsDeviceMotionEvent("");
        break;
      case "deviceorientationevent":
        ev = new KsDeviceOrientationEvent("");
        break;
      case "dragevent":
        ev = new KsDragEvent("");
        break;
      case "hashchangeevent":
        ev = new KsHashChangeEvent("");
        break;
      case "messageevent":
        ev = new KsMessageEvent("");
        break;
      case "storageevent":
        ev = new KsStorageEvent("");
        break;
      case "textevent":
        ev = new KsTextEvent("");
        break;
      case "touchevent":
        ev = new KsTouchEvent("");
        break;
      default:
        throw new DOMException(
          "createEvent('" + interfaceName + "') is not supported",
          "NotSupportedError",
        );
    }
    // Spec: createEvent's result has its initialized flag UNSET;
    // dispatching before initEvent throws InvalidStateError. We
    // approximate by clearing the flag; dispatch checks it.
    const state = eventState(ev);
    state.initialized = false;
    state.dispatched = false;
    return ev;
  },
};
for (const proto of [DocumentImpl.prototype, DetachedDocument.prototype]) {
  Object.defineProperties(proto, Object.getOwnPropertyDescriptors(sharedDocumentMembers));
}

// Keep XMLDocument's interface identity separate from other Document nodes.
class XMLDocument extends DetachedDocument implements Idl.XMLDocument {
  static [Symbol.hasInstance](v: unknown): boolean {
    return v != null && XMLDocument.prototype.isPrototypeOf(v);
  }
}

Object.defineProperty(DetachedDocument.prototype, "importNode", {
  value: function importNode(this: DetachedDocument, node: unknown, deep?: unknown) {
    if (node === null || typeof node !== "object") {
      throw new TypeError("importNode: node must be a Node");
    }
    if ("nodeType" in node && node.nodeType === DOCUMENT_NODE) {
      throw new DOMException("importNode: cannot import a Document", "NotSupportedError");
    }
    if (isShadowRootNode(node)) {
      throw new DOMException("importNode: cannot import a ShadowRoot", "NotSupportedError");
    }
    if ("cloneNode" in node && typeof node.cloneNode === "function") {
      const clone: unknown = node.cloneNode(Boolean(deep));
      if (node instanceof AttrCls && clone instanceof AttrCls) stampOwnerDocument(clone, this);
      return clone;
    }
    throw new TypeError("importNode: node must be a Node");
  },
  writable: true,
  configurable: true,
  enumerable: true,
});

// The Node constants, also inherited by XMLDocument.
Object.assign(DetachedDocument.prototype, {
  ELEMENT_NODE: 1,
  ATTRIBUTE_NODE: 2,
  TEXT_NODE: 3,
  CDATA_SECTION_NODE: 4,
  ENTITY_REFERENCE_NODE: 5,
  ENTITY_NODE: 6,
  PROCESSING_INSTRUCTION_NODE: 7,
  COMMENT_NODE: 8,
  DOCUMENT_NODE: 9,
  DOCUMENT_TYPE_NODE: 10,
  DOCUMENT_FRAGMENT_NODE: 11,
  NOTATION_NODE: 12,
});

// ---------------------------------------------------------------------
// Exports.
function normalizeWeight(raw: unknown): number {
  const s = String(raw ?? "400")
    .trim()
    .toLowerCase();
  if (s === "normal") return 400;
  if (s === "bold") return 700;
  const n = Number.parseInt(s, 10);
  return Number.isFinite(n) ? n : 400;
}

function normalizeFontStyle(raw: unknown): string {
  const s = String(raw ?? "normal")
    .trim()
    .toLowerCase();
  if (s.startsWith("italic")) return "italic";
  if (s.startsWith("oblique")) return "oblique";
  return "normal";
}

// Parse family, weight, and style from a CSS font shorthand for `FontFaceSet.check()`.
function parseFontShorthand(shorthand: string): { family: string; weight: number; style: string } {
  const sizeRe =
    /(?:^|\s)(?:(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)(?:px|pt|pc|in|cm|mm|q|em|rem|ex|ch|lh|rlh|vw|vh|vmin|vmax|cap|ic|%)|(?:xx-small|x-small|small|medium|large|x-large|xx-large|xxx-large|smaller|larger))(?:\s*\/\s*[^\s]+)?(?=\s)/i;
  const match = sizeRe.exec(shorthand);
  const beforeSize = match ? shorthand.slice(0, match.index).trim() : "";
  const afterSize = match ? shorthand.slice(match.index + match[0].length) : shorthand;
  const first = afterSize.split(",")[0]?.trim() ?? "";
  const family = first.replace(/^["']|["']$/g, "").toLowerCase();
  let weight = 400;
  let style = "normal";
  for (const token of beforeSize.split(/\s+/)) {
    const lower = token.toLowerCase();
    if (lower === "italic" || lower === "oblique") style = lower;
    else if (lower === "bold") weight = 700;
    else if (/^\d{1,4}$/.test(lower)) weight = Number.parseInt(lower, 10);
  }
  return { family, weight, style };
}

export {
  DocumentImpl,
  DOMImplementationCls,
  DetachedDocument,
  XMLDocument,
  __ks_detachedDocument_location_get,
  __ks_detachedDocument_location_set,
};

ksInternals.formBehindProxy = formBehindProxy;
ksInternals.reportException = reportException;

// For page-script's HTMLElement constructor: a wrapper with no upgrade.
// `new CustomElementCtor()` already runs the user constructor, and a
// second run throws when V8 re-initializes private fields.
ksInternals.createElementNoUpgrade = (tag: string) => {
  try {
    const id = dom.createElement(String(tag).toLowerCase());
    return nodeFor(id);
  } catch {
    return null;
  }
};
ksInternals.inScriptlessDocument = inScriptlessDocument;
