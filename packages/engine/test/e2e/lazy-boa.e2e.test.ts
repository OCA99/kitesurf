// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Verifies Boa stays uninitialized during V8-only navigations while preserving CSS Typed OM
// iterable method identities, pre-script V8 intrinsic snapshots, and layoutMode="off".

import { expect, test } from "./harness";
import { setContent } from "./set-content";
import { targetIdForSession } from "./connect";

test("V8-only navigation does not boot Boa until Boa execution occurs", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><div id="x">hello</div><script>
      window.__v8Iter = [
        CSSUnparsedValue.prototype.entries === Array.prototype.entries,
        CSSUnparsedValue.prototype.keys === Array.prototype.keys,
        CSSUnparsedValue.prototype.values === Array.prototype.values,
        CSSUnparsedValue.prototype.forEach === Array.prototype.forEach,
        CSSUnparsedValue.prototype[Symbol.iterator] === Array.prototype[Symbol.iterator],
        CSSNumericArray.prototype.values === Array.prototype.values,
        CSSTransformValue.prototype.forEach === Array.prototype.forEach,
        Array.from(new CSSUnparsedValue(["a", "b"])).join(","),
      ];
    </script>`,
  );

  const session = await page.createCDPSession();
  try {
    const targetId = await targetIdForSession(session);
    const before = await session.send("Kitesurf.getMemoryStats", { targetId });
    if (!before.bridge) {
      throw new Error(`missing bridge stats in ${JSON.stringify(before).slice(0, 200)}`);
    }
    expect(before.bridge.boaHeapBytes, "Boa heap stays empty before Boa runs").toBe(0);
    expect(
      before.bridge.internerQueueIdle,
      "Boa context queue is uninitialized before Boa runs",
    ).toBe(0);

    const out = await page.evaluate(() => {
      const getProto = (name: string): Record<PropertyKey, unknown> => {
        const value: unknown = Reflect.get(globalThis, name);
        if (typeof value !== "function") throw new Error(`missing constructor ${name}`);
        return value.prototype as Record<PropertyKey, unknown>;
      };
      return {
        v8Iter: Reflect.get(globalThis, "__v8Iter"),
        boaNumericValues: getProto("CSSNumericArray").values === Array.prototype.values,
        boaTransformForEach: getProto("CSSTransformValue").forEach === Array.prototype.forEach,
      };
    });

    expect(out.v8Iter).toEqual([true, true, true, true, true, true, true, "a,b"]);
    expect(out.boaNumericValues).toBe(true);
    expect(out.boaTransformForEach).toBe(true);
  } finally {
    await session.detach().catch(() => {});
  }
});

test("V8 intrinsics snapshot runs before page scripts even when Boa boots lazily", async ({
  page,
}) => {
  await setContent(
    page,
    `<!doctype html><script>
      Array.prototype.entries = function tamperedEntries() {
        throw new Error("tampered");
      };
      Array.prototype.values = function tamperedValues() {
        throw new Error("tampered");
      };
    </script>`,
  );

  // If ks_snapshot_v8_intrinsics() had not run before the script above, Boa would snapshot
  // the tampered methods instead of pristine Array.prototype.{entries,values}, breaking identity.
  const out = await page.evaluate(() => {
    const unparsed = new CSSUnparsedValue(["a", "b"]);
    return {
      entriesMatchesBoaIntrinsic: CSSUnparsedValue.prototype.entries === Array.prototype.entries,
      valuesMatchesBoaIntrinsic: CSSUnparsedValue.prototype.values === Array.prototype.values,
      iterated: Array.from(unparsed.entries()).map(([i, v]) => `${i}:${String(v)}`),
    };
  });

  expect(out.entriesMatchesBoaIntrinsic).toBe(true);
  expect(out.valuesMatchesBoaIntrinsic).toBe(true);
  expect(out.iterated).toEqual(["0:a", "1:b"]);
});

test("layoutMode off survives Page.setDocumentContent without promoting to full", async ({
  page,
}) => {
  const session = await page.createCDPSession();
  try {
    const targetId = await targetIdForSession(session);
    await session.send("Kitesurf.setLayoutMode", { mode: "off", targetId });
    const frameTree = await session.send("Page.getFrameTree");
    await session.send("Page.setDocumentContent", {
      frameId: frameTree.frameTree.frame.id,
      html: `<!doctype html><div id="box" style="width:200px;height:100px">hi</div>`,
    });
    const mode = await session.send("Kitesurf.getLayoutMode", { targetId });
    expect(mode.mode).toBe("off");
    const rect = await page.evaluate(() => {
      const r = document.getElementById("box")?.getBoundingClientRect();
      return r ? [r.width, r.height] : null;
    });
    // layoutMode="off" falls back to dom-shim cheap geometry rather than 200x100 Taffy layout.
    expect(rect).not.toEqual([200, 100]);
  } finally {
    await session.detach().catch(() => {});
  }
});
