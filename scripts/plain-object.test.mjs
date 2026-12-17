// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  DomHandle,
  initSync,
  ks_parse_inline_style,
  ks_parse_stylesheet_structured,
} from "../packages/core/pkg/kitesurf_core.js";

const wasmPath = fileURLToPath(
  new URL("../packages/core/pkg/kitesurf_core_bg.wasm", import.meta.url),
);
const dtsPath = fileURLToPath(new URL("../packages/core/pkg/kitesurf_core.d.ts", import.meta.url));

initSync({ module: await readFile(wasmPath) });

test("plain_object decodes nested trees, Unicode, >255-unit strings, and skip_if_undefined", () => {
  const longAttr = "a".repeat(320);
  const longText = "héllo 🌍 日本語 " + "b".repeat(300);
  const html = `<!doctype html><html><head><style>
    .hidden { display: none; }
    .invis { visibility: hidden; }
    .box { width: 120px; height: 40px; color: red; }
    .box::before { content: "hi"; color: blue; }
  </style></head><body>
    <div id="uni" class="box" data-emoji="🚀✨ café 日本語" data-long="${longAttr}">${longText}</div>
    <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">
      <a xlink:href="#target"><rect width="5" height="5"/></a>
    </svg>
    <div class="hidden">gone</div>
    <div class="invis">invis</div>
  </body></html>`;

  const dom = new DomHandle(html, "https://example.test/");
  try {
    dom.setViewport(800, 600);
    dom.resolveLayout();

    const doc = dom.getDocument(-1, false);
    assert.ok(doc);
    assert.equal(doc.nodeType, 9);
    assert.equal(doc.documentURL, "https://example.test/");
    assert.ok(Array.isArray(doc.children));
    assert.equal("attributes" in doc, false);
    assert.equal("shadowRoots" in doc, false);

    const uniId = dom.querySelector("#uni");
    const uniInfo = dom.nodeInfo(uniId);
    assert.ok(uniInfo);
    assert.equal(uniInfo.localName, "div");
    assert.ok(Array.isArray(uniInfo.attributes));
    const attrMap = new Map();
    for (let i = 0; i < uniInfo.attributes.length; i += 2) {
      attrMap.set(uniInfo.attributes[i], uniInfo.attributes[i + 1]);
    }
    assert.equal(attrMap.get("data-emoji"), "🚀✨ café 日本語");
    assert.equal(attrMap.get("data-long"), longAttr);
    assert.equal("children" in uniInfo, false);

    const uniSubtree = dom.nodeSubtree(uniId, 1, false);
    assert.equal(uniSubtree?.children?.[0]?.nodeValue, longText);

    const svgA = dom.querySelector("a");
    const attrs = dom.attributeList(svgA);
    assert.ok(attrs?.attributeNamespaces?.length);
    assert.equal(attrs.attributeNamespaces[0].prefix, "xlink");
    assert.equal(attrs.attributeNamespaces[0].localName, "href");

    const hiddenId = dom.querySelector(".hidden");
    const invisId = dom.querySelector(".invis");
    const notRendered = dom.notRenderedNodeIds();
    assert.ok(Array.isArray(notRendered.displayNone));
    assert.ok(Array.isArray(notRendered.invisible));
    assert.ok(notRendered.displayNone.includes(hiddenId));
    assert.ok(notRendered.invisible.includes(invisId));

    const cs = dom.computedStyle(uniId);
    assert.ok(Array.isArray(cs) && cs.length > 200);
    const color = cs.find((p) => p.name === "color");
    assert.equal(color?.value, "rgb(255, 0, 0)");
    assert.equal("computed" in color, false);
    assert.equal("unresolved" in color, false);

    const before = dom.computedStylePseudo(uniId, "::before");
    assert.ok(Array.isArray(before) && before.length > 200);

    const rects = dom.getContentRects(uniId);
    assert.ok(Array.isArray(rects) && rects.length === 1);
    assert.equal(rects[0].width, 120);
    assert.equal(rects[0].hasBox, true);

    assert.deepEqual(dom.takeTransitionEvents(), []);
    assert.deepEqual(dom.takeAnimationEvents(), []);
  } finally {
    dom.free();
  }
});

test("plain_object decodes non-empty TransitionEvent and AnimationEvent batches", () => {
  const html = `<!doctype html><html><head><style>
    @keyframes fade { from { opacity: 0; } to { opacity: 1; } }
    #tr { background-color: rgb(255, 0, 0); transition: background-color 1s linear; }
    #anim { animation: fade 1s linear; }
  </style></head><body><div id="tr">t</div><div id="anim">a</div></body></html>`;
  const dom = new DomHandle(html, "https://example.test/");
  try {
    dom.setViewport(800, 600);
    dom.setAnimationEventsRequested(true);
    dom.resolveLayout();

    const animId = dom.querySelector("#anim");
    const animEvents = dom.takeAnimationEvents();
    assert.ok(animEvents.length >= 1);
    assert.deepEqual(animEvents[0], {
      nodeId: animId,
      type: "animationstart",
      animationName: "fade",
      elapsedTime: 0,
    });

    const trId = dom.querySelector("#tr");
    dom.setAttribute(trId, "style", "background-color: rgb(0, 0, 255)");
    dom.resolveLayout();

    const trEvents = dom.takeTransitionEvents();
    assert.ok(trEvents.length >= 1);
    assert.equal(trEvents[0].nodeId, trId);
    assert.equal(trEvents[0].type, "transitionrun");
    assert.equal(trEvents[0].propertyName, "background-color");
    assert.equal(trEvents[0].elapsedTime, 0);
  } finally {
    dom.free();
  }
});

test("plain_object decodes CSS inline/stylesheet structs and >64 KiB oversized payloads", () => {
  const inline = ks_parse_inline_style("color: red !important; margin: 4px;");
  assert.ok(Array.isArray(inline) && inline.length >= 2);
  assert.deepEqual(inline[0], { name: "color", value: "red", important: true });
  assert.equal("important" in inline[1], false);

  const css = Array.from(
    { length: 60 },
    (_, i) => `.c${i}, #id${i} > span { color: red !important; margin: ${i}px; }`,
  ).join("\n");
  const sheet = ks_parse_stylesheet_structured(css);
  assert.equal(sheet.rules.length, 60);
  assert.ok(Array.isArray(sheet.rules[0].selector_specificities));
  assert.equal(sheet.rules[0].selector_specificities.length, 2);
  assert.equal(sheet.rules[0].declarations[0].important, true);
  assert.equal("important" in sheet.rules[0].declarations[1], false);

  // Oversized payload (>64 KiB) exercises the owned Box<[u8]> + __wbindgen_free path.
  const rows = Array.from(
    { length: 1400 },
    (_, i) => `<p data-id="row-${i}" class="item">Payload ${i} 🚀 日本語</p>`,
  ).join("");
  const dom = new DomHandle(`<div>${rows}</div>`, "https://example.test/");
  try {
    const doc = dom.getDocument(-1, false);
    const body = doc?.children?.[0]?.children?.[1];
    const div = body?.children?.[0];
    assert.equal(div?.children?.length, 1400);
    assert.equal(div?.children?.[1399]?.children?.[0]?.nodeValue, "Payload 1399 🚀 日本語");
  } finally {
    dom.free();
  }
});

test("plain_object resists Object.prototype setters and emits TypeScript interfaces", async () => {
  let setterFired = 0;
  const props = ["attributes", "children", "computed", "important", "hasBox", "rules"];
  for (const prop of props) {
    Object.defineProperty(Object.prototype, prop, {
      configurable: true,
      set() {
        setterFired++;
      },
      get() {
        return undefined;
      },
    });
  }
  try {
    const dom = new DomHandle('<div id="x"><p>hi</p></div>', "https://example.test/");
    try {
      const doc = dom.getDocument(-1, false);
      assert.ok(doc?.children?.length);
      const inline = ks_parse_inline_style("color: red !important;");
      assert.equal(inline[0].important, true);
      const sheet = ks_parse_stylesheet_structured("div { color: red !important; }");
      assert.equal(sheet.rules.length, 1);
    } finally {
      dom.free();
    }
    assert.equal(setterFired, 0);
  } finally {
    for (const prop of props) delete Object.prototype[prop];
  }

  const dts = await readFile(dtsPath, "utf8");
  for (const iface of [
    "export interface KsAttributeList",
    "export interface KsAttributeNamespace",
    "export interface KsLayoutRect",
    "export interface CdpComputedProp",
    "export interface CdpInlineProp",
    "export interface CdpParsedRule",
    "export interface CdpParsedSheet",
    "export interface NotRenderedIds",
  ]) {
    assert.ok(dts.includes(iface), `missing ${iface} in kitesurf_core.d.ts`);
  }
});
