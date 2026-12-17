// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Implements shadow roots and slots plus declarative shadow-root conversion.

import type { WrapperInfo } from "../node-base.js";
import type * as Idl from "../idl/types.generated.js";
import {
  customElementIsValue,
  declarativeShadowRoots,
  dom,
  inScriptlessDocument,
  isElementNode,
  ksGlobalByKey,
  liveDocument,
  nodeFor,
  shadowRootFor,
  shadowRootModes,
  shadowRootOptions,
} from "../state.js";
import { ensureTemplateContent, isTemplateElement } from "../node-base.js";
import { nodeOwnerDoc } from "../registries.js";
import type { NodeBase } from "../node-base.js";
import { ELEMENT_NODE, HTML_NS, TEXT_NODE } from "../constants.js";
import { recordCdpMutation } from "../record.js";
import { Element } from "./element.js";
import { defineAttribute } from "./reflect.js";
import { HTMLElement, checkInternalConstruct } from "./html-element.js";

// tag-attributes.ts installs name.
interface HTMLSlotElement extends Pick<Idl.HTMLSlotElement, "name"> {}

function isSlotInShadowTree(slotId: number): boolean {
  try {
    return dom.containingShadowRootId(slotId) >= 0;
  } catch {
    return false;
  }
}

// Only Element and Text are slottable. A ProcessingInstruction is backed by a text node, so
// Rust assigns it to a slot like one.
function directAssignedNodes(slotId: number): NodeBase[] {
  return Array.from(dom.assignedNodesOf(slotId))
    .map((id) => nodeFor(id))
    .filter(
      (n): n is NodeBase => n !== null && (n.nodeType === ELEMENT_NODE || n.nodeType === TEXT_NODE),
    );
}

// DOM "find flattened slottables": a slot's assigned nodes, recursing through
// nested slots and using its own slottable children when nothing is assigned.
// https://dom.spec.whatwg.org/#find-flattened-slottables
function findFlattenedSlottables(slot: HTMLSlotElement, visited = new Set<number>()): NodeBase[] {
  if (!isSlotInShadowTree(slot._id) || visited.has(slot._id)) return [];
  visited.add(slot._id);

  let slottables = directAssignedNodes(slot._id);
  if (slottables.length === 0) {
    slottables = Array.from(slot.childNodes).filter(
      (n) => n.nodeType === ELEMENT_NODE || n.nodeType === TEXT_NODE,
    );
  }

  const result: NodeBase[] = [];
  for (const node of slottables) {
    if (node instanceof HTMLSlotElement && isSlotInShadowTree(node._id)) {
      result.push(...findFlattenedSlottables(node, visited));
    } else {
      result.push(node);
    }
  }
  return result;
}

// Slots take their assigned nodes from the wasm DOM; there is no assign().
class HTMLSlotElement extends HTMLElement implements Idl.HTMLSlotElement {
  constructor(nodeId: number, info: WrapperInfo, token?: symbol) {
    super(nodeId, info);
    checkInternalConstruct(token, "HTMLSlotElement");
  }
  assignedNodes(options?: Idl.AssignedNodesOptions): Idl.Node[] {
    try {
      return options?.flatten ? findFlattenedSlottables(this) : directAssignedNodes(this._id);
    } catch {
      return [];
    }
  }
  assignedElements(options?: Idl.AssignedNodesOptions): Idl.Element[] {
    return this.assignedNodes(options).filter((n): n is Idl.Element => n.nodeType === ELEMENT_NODE);
  }
}

// DOM §4.9: built-in HTML elements allowed to host a shadow root.
// https://dom.spec.whatwg.org/#dom-element-attachshadow
const SHADOW_HOST_SAFELIST = new Set([
  "article",
  "aside",
  "blockquote",
  "body",
  "div",
  "footer",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "header",
  "main",
  "nav",
  "p",
  "section",
  "span",
]);

const FORBIDDEN_CUSTOM_ELEMENT_NAMES = new Set([
  "annotation-xml",
  "color-profile",
  "font-face",
  "font-face-src",
  "font-face-uri",
  "font-face-format",
  "font-face-name",
  "missing-glyph",
]);

// HTML §4.13.3: valid custom element name (ASCII lowercase start, contains '-',
// no ASCII uppercase, ASCII whitespace, NUL, '/', '>', or forbidden names).
// https://html.spec.whatwg.org/#valid-custom-element-name
function isValidCustomElementName(localName: string): boolean {
  if (localName.length < 2 || FORBIDDEN_CUSTOM_ELEMENT_NAMES.has(localName)) return false;
  const first = localName.charCodeAt(0);
  if (first < 0x61 || first > 0x7a) return false;
  let hasHyphen = false;
  for (let i = 1; i < localName.length; i++) {
    const c = localName.charCodeAt(i);
    if (c === 0x2d) {
      hasHyphen = true;
    } else if (
      (c >= 0x41 && c <= 0x5a) ||
      c === 0x00 ||
      c === 0x09 ||
      c === 0x0a ||
      c === 0x0c ||
      c === 0x0d ||
      c === 0x20 ||
      c === 0x2f ||
      c === 0x3e
    ) {
      return false;
    }
  }
  return hasHyphen;
}

function isValidShadowHostName(localName: string): boolean {
  return SHADOW_HOST_SAFELIST.has(localName) || isValidCustomElementName(localName);
}

Object.defineProperty(Element.prototype, "attachShadow", {
  value: function attachShadow(this: Element, opts: Idl.ShadowRootInit) {
    if (this.nodeType !== ELEMENT_NODE) {
      throw new TypeError("Illegal invocation");
    }
    const mode = opts && opts.mode;
    if (mode !== "open" && mode !== "closed") {
      throw new TypeError(
        "Failed to execute 'attachShadow' on 'Element': mode must be 'open' or 'closed'",
      );
    }
    if (this.namespaceURI !== HTML_NS || !isValidShadowHostName(this.localName)) {
      throw new DOMException(
        "Failed to execute 'attachShadow' on 'Element': This element does not support attachShadow",
        "NotSupportedError",
      );
    }
    const existingId = dom.shadowRootId(this._id);
    if (existingId >= 0) {
      // DOM "attach a shadow root": a declarative root with the same mode is emptied, stops
      // being declarative, and is returned. Server-rendered web components (for example
      // NumberFlow) hydrate this way.
      if (declarativeShadowRoots.has(existingId) && shadowRootModes.get(existingId) === mode) {
        const existing = shadowRootFor(existingId);
        if (existing) {
          declarativeShadowRoots.delete(existingId);
          // replaceChildren puts the adopted-stylesheet mirrors back after emptying the root.
          existing.replaceChildren();
          return existing;
        }
      }
      throw new DOMException(
        "Shadow root cannot be created on a host which already hosts a shadow root",
        "NotSupportedError",
      );
    }
    // HTML §4.13.3: a custom element whose definition disables shadow roots cannot attach one.
    const customElements: unknown = ksGlobalByKey.customElements;
    const checkDisabled =
      customElements && typeof customElements === "object"
        ? Reflect.get(customElements, Symbol.for("kitesurf.customElementDisabledFeatures"))
        : undefined;
    if (typeof checkDisabled === "function") {
      const isAttr = customElementIsValue.get(this) ?? this.getAttribute("is") ?? "";
      const isDisabled = checkDisabled as (
        localName: string,
        isAttr: string,
        feature: string,
      ) => boolean;
      if (isDisabled(this.localName, isAttr, "shadow")) {
        throw new DOMException(
          "Failed to execute 'attachShadow' on 'Element': Shadow root is disabled for this custom element",
          "NotSupportedError",
        );
      }
    }
    const rootId = dom.attachShadow(this._id, mode);
    if (rootId < 0) {
      throw new DOMException("Unable to attach a shadow root here", "NotSupportedError");
    }
    shadowRootModes.set(rootId, mode);
    shadowRootOptions.set(rootId, {
      delegatesFocus: Boolean(opts.delegatesFocus),
      serializable: Boolean(opts.serializable),
      clonable: Boolean(opts.clonable),
    });
    try {
      // Depth 0 keeps the event small whatever the root holds; clients request its children.
      const root = dom.nodeSubtree(rootId, 0, false);
      if (root) {
        recordCdpMutation({
          kind: "shadowRootPushed",
          hostId: this._id,
          root,
        });
      }
    } catch {}
    const root = shadowRootFor(rootId);
    // nodeFor wraps a new shadow root node as a ShadowRoot; returning null
    // here was a broken invariant, as mintedNode treats one.
    if (!root)
      throw new TypeError(`dom-shim: new shadow root ${rootId} did not wrap as a ShadowRoot`);
    // DOM "attach a shadow root": the root's node document is its host's. The
    // live document has no registry entry, so only a foreign host is stamped.
    const hostOwner = this.ownerDocument;
    if (hostOwner && hostOwner !== liveDocument()) nodeOwnerDoc.set(root, hostOwner);
    return root;
  },
  writable: true,
  enumerable: true,
  configurable: true,
});

defineAttribute(Element.prototype, "shadowRoot", {
  get() {
    // Query wasm state so shadow roots survive wrapper-cache eviction.
    const rootId = dom.shadowRootId(this._id);
    if (rootId < 0) return null;
    if (shadowRootModes.get(rootId) === "closed") return null;
    return shadowRootFor(rootId);
  },
});

// `contextHost` is the element a fragment was parsed into: during parsing it is the fragment's
// root, so a template that is its direct child never gives it a shadow root.
export function applyDeclarativeShadowRoots(
  root: Pick<Idl.Document, "querySelectorAll">,
  contextHost?: number,
  preScannedTemplateIds?: readonly number[],
): void {
  // Blitz parses declarative shadow templates as ordinary templates.
  let tpls: ArrayLike<unknown> | null = null;
  if (preScannedTemplateIds !== undefined) {
    if (preScannedTemplateIds.length === 0) return;
    const wrapped: Element[] = [];
    for (let i = 0; i < preScannedTemplateIds.length; i++) {
      const el = nodeFor(preScannedTemplateIds[i]);
      if (isElementNode(el)) wrapped.push(el);
    }
    tpls = wrapped;
  } else {
    try {
      tpls = root.querySelectorAll("template[shadowrootmode]");
    } catch {
      return;
    }
  }
  if (!tpls || !tpls.length) return;
  for (let i = 0; i < tpls.length; i++) {
    // The selector returns element wrappers, though NodeList types items as Node.
    const tpl = tpls[i] as Element;
    const hostNode = tpl.parentNode;
    if (!hostNode || hostNode.nodeType !== ELEMENT_NODE) continue;
    // nodeFor wraps every element node in an HTMLElement subclass, including namespace aliases.
    const host = hostNode as HTMLElement;
    if (host._id === contextHost) continue;
    const mode = (tpl.getAttribute("shadowrootmode") || "").toLowerCase();
    if (mode !== "open" && mode !== "closed") continue;
    // A host keeps its first declared root; a later template stays an ordinary template.
    if (dom.shadowRootId(host._id) >= 0) continue;
    let shadow: Idl.ShadowRoot;
    try {
      shadow = host.attachShadow({
        mode,
        delegatesFocus: tpl.hasAttribute("shadowrootdelegatesfocus"),
        slotAssignment: "named",
        serializable: tpl.hasAttribute("shadowrootserializable"),
        clonable: tpl.hasAttribute("shadowrootclonable"),
      });
    } catch {
      continue;
    }
    const declaredId = dom.shadowRootId(host._id);
    if (declaredId >= 0) declarativeShadowRoots.add(declaredId);
    try {
      const content = tpl.content;
      while (content && content.firstChild) shadow.appendChild(content.firstChild);
      tpl.remove();
    } catch {}
    // Nested declarations become reachable only after the outer template content moves.
    applyDeclarativeShadowRoots(shadow);
  }
}

function shadowRootFlags(rootId: number): number {
  const options = shadowRootOptions.get(rootId);
  return (
    (shadowRootModes.get(rootId) === "closed" ? 1 : 0) |
    (options?.delegatesFocus ? 2 : 0) |
    (options?.serializable ? 4 : 0) |
    (options?.clonable ? 8 : 0)
  );
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-element-gethtml
export function getHTMLOf(node: Element, options: unknown): string {
  const fail = (what: string): never => {
    throw new TypeError(`Failed to execute 'getHTML': ${what}`);
  };
  let serializable = false;
  let listed: unknown[] = [];
  if (options !== undefined && options !== null) {
    if (typeof options !== "object" && typeof options !== "function") {
      fail("The provided value is not of type 'GetHTMLOptions'.");
    }
    serializable = Boolean(Reflect.get(options, "serializableShadowRoots"));
    const roots: unknown = Reflect.get(options, "shadowRoots");
    if (roots !== undefined) {
      if (typeof roots !== "object" || roots === null || !(Symbol.iterator in roots)) {
        fail("The provided value cannot be converted to a sequence.");
      }
      listed = Array.from(roots as Iterable<unknown>);
    }
  }
  const ids: number[] = [];
  const seen = new Set<number>();
  const add = (id: number): void => {
    if (seen.has(id)) return;
    seen.add(id);
    ids.push(id);
  };
  for (const root of listed) {
    // Only a real ShadowRoot wrapper counts, so a forged id cannot reach a closed root.
    const id: unknown = typeof root === "object" && root !== null ? Reflect.get(root, "_id") : null;
    if (typeof id !== "number" || shadowRootFor(id) !== root) {
      fail("Failed to convert value to 'ShadowRoot'.");
    }
    add(id as number);
  }
  const target = isTemplateElement(node._id) ? ensureTemplateContent(node._id)._id : node._id;
  if (serializable) {
    for (const id of dom.shadowRootsIn(target)) {
      if (shadowRootOptions.get(id)?.serializable) add(id);
    }
  }
  const flags = Uint8Array.from(ids, shadowRootFlags);
  return dom.getHTML(target, Uint32Array.from(ids), flags, inScriptlessDocument(node));
}

// https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-element-sethtmlunsafe
// Parses as innerHTML does, then attaches the declarative shadow roots that innerHTML ignores.
export function setHTMLUnsafeOn(node: Element, html: unknown): void {
  node.innerHTML = String(html);
  const target = isTemplateElement(node._id) ? ensureTemplateContent(node._id) : node;
  applyDeclarativeShadowRoots(target, node._id);
}

// Defaults keep the WebIDL lengths: getHTML takes 0 required arguments, setHTMLUnsafe 1.
Element.prototype.getHTML = function getHTML(this: Element, options: unknown = undefined): string {
  return getHTMLOf(this, options);
};
Element.prototype.setHTMLUnsafe = function setHTMLUnsafe(this: Element, html: unknown): void {
  setHTMLUnsafeOn(this, html);
};

export { HTMLSlotElement };
