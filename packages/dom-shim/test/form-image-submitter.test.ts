// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// An image submitter's entry-list entries: name.x and name.y at the selected
// coordinate, or bare x and y when it has no name, per HTML's "Constructing
// the entry list" algorithm. The selected coordinate starts at (0, 0).

import { beforeEach, expect, it } from "vitest";
import {
  COMMENT_NODE,
  DOCUMENT_FRAGMENT_NODE,
  DOCUMENT_NODE,
  ELEMENT_NODE,
  HTML_NS,
  TEXT_NODE,
} from "../src/constants.js";
import { buildDocument } from "../src/index.js";
import { Element, InternalElementCtorToken, resolveElementClass } from "../src/element/index.js";
import {
  CommentNode,
  GenericNode,
  TextNode,
  type NodeBase,
  type WrapperInfo,
} from "../src/node-base.js";
import { FormData } from "../src/form-data.js";
import { collectFormEntries } from "../src/element/forms/submission.js";
import { setNodeFor, setNodePeek } from "../src/state.js";
import type { HTMLFormElement } from "../src/element/forms/form.js";
import type { HTMLInputElement } from "../src/element/forms/input.js";
import type { HTMLButtonElement } from "../src/element/forms/button.js";

interface FakeNode {
  nodeType: number;
  nodeName: string;
  localName: string;
  nodeValue: string;
  namespaceURI?: string;
  parent: number;
  childIds: number[];
  attributes: string[];
}

// A minimal wasm DOM: ids, identity, child links and the attribute store the
// shim reads. The tests build the tree straight through it, so the DOM
// insertion APIs and their validation are not exercised here.
class FakeDom {
  nodes: FakeNode[] = [];
  constructor() {
    this.nodes.push(this.node(DOCUMENT_NODE, "#document", ""));
  }
  private node(
    nodeType: number,
    nodeName: string,
    localName: string,
    nodeValue = "",
    namespaceURI?: string,
  ): FakeNode {
    return {
      nodeType,
      nodeName,
      localName,
      nodeValue,
      namespaceURI,
      parent: -1,
      childIds: [],
      attributes: [],
    };
  }
  documentNodeId(): number {
    return 0;
  }
  nodeInfo(id: number): WrapperInfo | null {
    return this.nodes[id] ?? null;
  }
  nodeIdentity(id: number): WrapperInfo | null {
    return this.nodes[id] ?? null;
  }
  attributeList(id: number): { attributes: string[]; attributeNamespaces: string[] } {
    return { attributes: this.nodes[id]?.attributes ?? [], attributeNamespaces: [] };
  }
  setAttribute(id: number, name: string, value: string): boolean {
    const node = this.nodes[id];
    if (!node) return false;
    for (let i = 0; i + 1 < node.attributes.length; i += 2) {
      if (node.attributes[i] === name) {
        node.attributes[i + 1] = value;
        return true;
      }
    }
    node.attributes.push(name, value);
    return true;
  }
  removeAttribute(id: number, name: string): boolean {
    const node = this.nodes[id];
    if (!node) return false;
    for (let i = 0; i + 1 < node.attributes.length; i += 2) {
      if (node.attributes[i] === name) {
        node.attributes.splice(i, 2);
        return true;
      }
    }
    return true;
  }
  childIds(id: number): number[] {
    return this.nodes[id]?.childIds.slice() ?? [];
  }
  childCount(id: number): number {
    return this.nodes[id]?.childIds.length ?? 0;
  }
  elementChildIds(id: number): Uint32Array {
    const out: number[] = [];
    for (const cid of this.nodes[id]?.childIds ?? []) {
      if (this.nodes[cid]?.nodeType === ELEMENT_NODE) out.push(cid);
    }
    return new Uint32Array(out);
  }
  childIdAt(id: number, index: number): number {
    return this.nodes[id]?.childIds[index] ?? -1;
  }
  parentId(id: number): number {
    return this.nodes[id]?.parent ?? -1;
  }
  createElement(tag: string): number {
    return this.push(this.node(ELEMENT_NODE, tag.toUpperCase(), tag));
  }
  createTextNode(text: string): number {
    return this.push(this.node(TEXT_NODE, "#text", "", text));
  }
  createComment(data: string): number {
    return this.push(this.node(COMMENT_NODE, "#comment", "", data));
  }
  createDocumentFragment(): number {
    return this.push(this.node(DOCUMENT_FRAGMENT_NODE, "#document-fragment", ""));
  }
  appendChildNode(parent: number, child: number): void {
    const parentNode = this.nodes[parent];
    const childNode = this.nodes[child];
    if (!parentNode || !childNode) return;
    this.detach(child);
    parentNode.childIds.push(child);
    childNode.parent = parent;
  }
  removeNode(id: number): void {
    this.detach(id);
  }
  setCheckboxChecked(_id: number, _checked: boolean): boolean {
    return true;
  }
  isInclusiveAncestor(ancestor: number, id: number): boolean {
    let cur = id;
    while (cur >= 0) {
      if (cur === ancestor) return true;
      cur = this.parentId(cur);
    }
    return false;
  }
  querySelectorAll(): number[] {
    return [];
  }
  startupScan(): {
    namedIds: string;
    shadowTemplates: number[];
    svgUses: number[];
    preloadLinks: number[];
    iframes: number[];
    scripts: number[];
  } {
    return {
      namedIds: "",
      shadowTemplates: [],
      svgUses: [],
      preloadLinks: [],
      iframes: [],
      scripts: [],
    };
  }
  querySelectorAllInSubtree(): number[] {
    return [];
  }
  descendantsOf(id: number): number[] {
    const out: number[] = [];
    const walk = (nodeId: number) => {
      for (const child of this.nodes[nodeId]?.childIds ?? []) {
        out.push(child);
        walk(child);
      }
    };
    walk(id);
    return out;
  }
  private push(node: FakeNode): number {
    this.nodes.push(node);
    return this.nodes.length - 1;
  }
  private detach(id: number): void {
    const node = this.nodes[id];
    if (!node || node.parent < 0) return;
    const siblings = this.nodes[node.parent]?.childIds;
    if (siblings) {
      const index = siblings.indexOf(id);
      if (index >= 0) siblings.splice(index, 1);
    }
    node.parent = -1;
  }
}

let dom: FakeDom;
let wrappers: Map<number, NodeBase>;

function nodeFor(id: number): NodeBase | null {
  if (id < 0) return null;
  const cached = wrappers.get(id);
  if (cached) return cached;
  const info = dom.nodeIdentity(id);
  if (!info) return null;
  let node: NodeBase;
  if (info.nodeType === ELEMENT_NODE) {
    const Cls = resolveElementClass(info.localName, HTML_NS);
    node = new Cls(id, info, InternalElementCtorToken);
  } else if (info.nodeType === TEXT_NODE) {
    node = new TextNode(id, info);
  } else if (info.nodeType === COMMENT_NODE) {
    node = new CommentNode(id, info);
  } else {
    node = new GenericNode(id, info);
  }
  wrappers.set(id, node);
  return node;
}

beforeEach(() => {
  dom = new FakeDom();
  // oxlint-disable-next-line kitesurf/no-chained-type-assertions -- partial DomHandle fixture.
  buildDocument(dom as unknown as Parameters<typeof buildDocument>[0], {
    pageUrl: "https://example.test/page",
    initialCookieString: "",
  });
  wrappers = new Map();
  setNodeFor(nodeFor);
  setNodePeek((id) => wrappers.get(id) ?? null);
});

function makeElement<T extends Element>(tag: string, attrs: Record<string, string>): T {
  const id = dom.createElement(tag);
  for (const [name, value] of Object.entries(attrs)) dom.setAttribute(id, name, value);
  const node = nodeFor(id);
  if (!(node instanceof Element)) throw new Error("expected Element wrapper");
  return node as T;
}

function buildForm(
  imageAttrs: Record<string, string> | null,
  submitButton: boolean,
): { form: HTMLFormElement; image: HTMLInputElement | null; button: HTMLButtonElement | null } {
  const form = makeElement<HTMLFormElement>("form", {});
  const query = makeElement("input", { name: "q", value: "x", type: "hidden" });
  dom.appendChildNode(form._id, query._id);
  let image: HTMLInputElement | null = null;
  if (imageAttrs !== null) {
    image = makeElement<HTMLInputElement>("input", { type: "image", ...imageAttrs });
    dom.appendChildNode(form._id, image._id);
  }
  let button: HTMLButtonElement | null = null;
  if (submitButton) {
    button = makeElement<HTMLButtonElement>("button", {
      type: "submit",
      name: "go-btn",
      value: "v",
    });
    dom.appendChildNode(form._id, button._id);
  }
  return { form, image, button };
}

function stringEntries(entries: ReadonlyArray<[name: string, value: string | File]>): string[] {
  return entries.map(([n, v]) => `${n}=${v}`);
}

it("an image submitter's entries are name.x and name.y at the initial coordinate", () => {
  const { form, image } = buildForm({ name: "go" }, false);
  expect(stringEntries(collectFormEntries(form, image, "UTF-8"))).toEqual([
    "q=x",
    "go.x=0",
    "go.y=0",
  ]);
});

it("an unnamed image submitter's entries are bare x and y", () => {
  const { form, image } = buildForm({}, false);
  expect(stringEntries(collectFormEntries(form, image, "UTF-8"))).toEqual(["q=x", "x=0", "y=0"]);
});

it("an image input that is not the submitter contributes no entries", () => {
  const { form, button } = buildForm({ name: "go" }, true);
  expect(stringEntries(collectFormEntries(form, button, "UTF-8"))).toEqual(["q=x", "go-btn=v"]);
});

it("FormData built with an image submitter carries its x and y entries", () => {
  const { form, image } = buildForm({ name: "go" }, false);
  const entries = [...new FormData(form, image)].map(([n, v]) => `${n}=${v}`);
  expect(entries).toEqual(["q=x", "go.x=0", "go.y=0"]);
});

it("FormData built with an unnamed image submitter carries bare x and y", () => {
  const { form, image } = buildForm({}, false);
  const entries = [...new FormData(form, image)].map(([n, v]) => `${n}=${v}`);
  expect(entries).toEqual(["q=x", "x=0", "y=0"]);
});

it("FormData built without a submitter has no image entries", () => {
  const { form } = buildForm({ name: "go" }, false);
  const entries = [...new FormData(form)].map(([n, v]) => `${n}=${v}`);
  expect(entries).toEqual(["q=x"]);
});
