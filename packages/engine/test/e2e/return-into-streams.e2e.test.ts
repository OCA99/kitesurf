// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

test("DOM.getOuterHTML and Accessibility streams ignore tampered stream prototypes", async ({
  page,
}) => {
  await setContent(
    page,
    `<div id="target"><h1>Title</h1><p>stream payload</p></div>
    <script>
      const hits = [];
      let controllerProto = null;
      let tampered = false;
      new ReadableStream({
        type: "bytes",
        start(c) {
          controllerProto = Object.getPrototypeOf(c);
          c.close();
        },
      });
      if (controllerProto) {
        for (const prop of ["byobRequest", "enqueue", "close"]) {
          Object.defineProperty(controllerProto, prop, {
            configurable: true,
            get() {
              hits.push(prop);
              throw new Error("tampered " + prop);
            },
          });
        }
        tampered = true;
      }
      globalThis.ReadableStream = function () {
        hits.push("ReadableStream");
        throw new Error("tampered ReadableStream");
      };
      globalThis.streamTamperState = () => ({ tampered, hits: hits.slice() });
    </script>`,
  );

  const session = await page.createCDPSession();
  try {
    const { root } = (await session.send("DOM.getDocument", { depth: -1 })) as {
      root: { nodeId: number };
    };
    const { outerHTML } = (await session.send("DOM.getOuterHTML", {
      nodeId: root.nodeId,
    })) as { outerHTML: string };
    expect(outerHTML).toContain("<h1>Title</h1>");
    expect(outerHTML).toContain("<p>stream payload</p>");

    const { nodes } = (await session.send("Accessibility.getFullAXTree")) as {
      nodes: Array<{ name?: { value?: string } }>;
    };
    expect(nodes.some((n) => n.name?.value === "Title")).toBe(true);
  } finally {
    await session.detach();
  }

  const state = await page.evaluate(`streamTamperState()`);
  expect(state).toEqual({ tampered: true, hits: [] });
});

test("pooled renderSceneRaw produces valid consecutive screenshots", async ({ page }) => {
  const blocks = Array.from(
    { length: 400 },
    (_, i) => `<div class="b" style="background:rgb(${i % 255},80,160)">row ${i}</div>`,
  ).join("");
  await setContent(
    page,
    `<style>.b { display: inline-block; width: 40px; height: 20px; margin: 2px; }</style>${blocks}`,
  );
  const first = await page.screenshot({ type: "png" });
  const second = await page.screenshot({ type: "png" });
  expect(first.byteLength).toBeGreaterThan(100);
  expect(second.byteLength).toBeGreaterThan(100);
  expect(Buffer.from(first)).toEqual(Buffer.from(second));
});
