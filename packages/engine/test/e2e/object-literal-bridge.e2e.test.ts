// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

type CdpNode = {
  nodeId: number;
  nodeName: string;
  attributes?: string[];
  children?: CdpNode[];
  childNodeCount?: number;
};

function findNode(root: CdpNode, pred: (node: CdpNode) => boolean): CdpNode | undefined {
  if (pred(root)) return root;
  for (const child of root.children ?? []) {
    const found = findNode(child, pred);
    if (found) return found;
  }
  return undefined;
}

test("bridged Object.defineProperty preserves explicit undefined accessors", async ({ page }) => {
  await setContent(
    page,
    `<script>
      const obj = {};
      Object.defineProperty(obj, "dataToAcc", { value: 42, writable: true, configurable: true });
      const origGet = () => 1;
      const origSet = (v) => { obj._v = v; };
      Object.defineProperty(obj, "clearGet", { get: origGet, set: origSet, configurable: true });
      Object.defineProperty(obj, "clearSet", { get: origGet, set: origSet, configurable: true });
      globalThis.bridgeTarget = obj;
      globalThis.inspectTarget = () => {
        const d1 = Object.getOwnPropertyDescriptor(obj, "dataToAcc");
        const d2 = Object.getOwnPropertyDescriptor(obj, "clearGet");
        const d3 = Object.getOwnPropertyDescriptor(obj, "clearSet");
        return {
          dataToAcc: {
            hasGet: "get" in d1,
            getUndef: d1.get === undefined,
            hasValue: "value" in d1,
          },
          clearGet: {
            hasGet: "get" in d2,
            getUndef: d2.get === undefined,
            sameSet: d2.set === origSet,
          },
          clearSet: {
            sameGet: d3.get === origGet,
            hasSet: "set" in d3,
            setUndef: d3.set === undefined,
          },
        };
      };
    </script>`,
  );

  const result = await page.evaluate(`(() => {
    Object.defineProperty(bridgeTarget, "dataToAcc", { get: undefined, configurable: true });
    Object.defineProperty(bridgeTarget, "clearGet", { get: undefined, configurable: true });
    Object.defineProperty(bridgeTarget, "clearSet", { set: undefined, configurable: true });
    return inspectTarget();
  })()`);

  expect(result).toEqual({
    dataToAcc: { hasGet: true, getUndef: true, hasValue: false },
    clearGet: { hasGet: true, getUndef: true, sameSet: true },
    clearSet: { sameGet: true, hasSet: true, setUndef: true },
  });
});

test("object_literal results ignore Object.prototype setters and omit unset optionals", async ({
  page,
}) => {
  await setContent(
    page,
    `<style>#box { width: 80px; height: 40px; color: rgb(1, 2, 3); }</style>
    <div id="box">hello</div><div id="empty"></div>
    <script>
      const hits = [];
      const poisoned = [];
      const define = Object.defineProperty;
      const poisonKey = (key, extra) => {
        const desc = Object.create(null);
        desc.configurable = true;
        desc.set = () => { hits.push(key); };
        if (extra) desc.get = () => extra;
        define(Object.prototype, key, desc);
        poisoned.push(key);
      };
      globalThis.poisonTarget = {};
      globalThis.installDescriptorPoison = () => {
        poisonKey("get", () => 999);
        poisonKey("set", () => {});
      };
      globalThis.installFieldPoison = () => {
        for (const key of [
          "attributes", "attributeNamespaces", "children", "childNodeCount",
          "name", "x", "y", "width", "height",
        ]) {
          poisonKey(key);
        }
      };
      globalThis.clearPoison = () => {
        while (poisoned.length) delete Object.prototype[poisoned.pop()];
      };
      globalThis.poisonHits = () => hits.slice();
    </script>`,
  );

  // Bridged data descriptors use a null-rooted prototype so Object.prototype.get/set
  // cannot turn them into invalid mixed descriptors.
  const descRes = await page.evaluate(`(() => {
    installDescriptorPoison();
    try {
      Object.defineProperty(poisonTarget, "x", {
        value: 7,
        writable: true,
        enumerable: true,
        configurable: true,
      });
      const d = Object.getOwnPropertyDescriptor(poisonTarget, "x");
      return { val: d && d.value, hits: poisonHits() };
    } finally {
      clearPoison();
    }
  })()`);
  expect(descRes).toEqual({ val: 7, hits: [] });

  // Multi-optional and required object_literal results must not trigger Object.prototype setters.
  const rectRes = await page.evaluate(`(() => {
    installFieldPoison();
    const r = document.getElementById("box").getBoundingClientRect();
    return { w: r.width, h: r.height };
  })()`);
  expect(rectRes).toEqual({ w: 80, h: 40 });

  const session = await page.createCDPSession();
  try {
    const { root: shallowRoot } = (await session.send("DOM.getDocument", { depth: 0 })) as {
      root: CdpNode;
    };
    expect("children" in shallowRoot).toBe(false);
    expect("documentURL" in shallowRoot).toBe(true);

    const { root } = (await session.send("DOM.getDocument", { depth: -1 })) as { root: CdpNode };
    const box = findNode(root, (n) => n.attributes?.includes("box") === true);
    const text = findNode(root, (n) => n.nodeName === "#text");
    expect(box).toBeDefined();
    expect(text).toBeDefined();
    expect("attributes" in box!).toBe(true);
    expect("children" in box!).toBe(true);
    expect("documentURL" in box!).toBe(false);
    expect("xmlVersion" in box!).toBe(false);
    expect("shadowRoots" in box!).toBe(false);
    expect("attributes" in text!).toBe(false);
    expect("attributeNamespaces" in box!).toBe(false);

    const { computedStyle } = (await session.send("CSS.getComputedStyleForNode", {
      nodeId: box!.nodeId,
    })) as { computedStyle: Array<{ name: string; value: string }> };
    expect(computedStyle.find((p) => p.name === "color")?.value).toBe("rgb(1, 2, 3)");
  } finally {
    await session.detach();
  }

  const hits = await page.evaluate(`(() => {
    const out = poisonHits();
    clearPoison();
    return out;
  })()`);
  expect(hits).toEqual([]);
});
