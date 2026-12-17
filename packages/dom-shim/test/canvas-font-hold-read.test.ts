// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { afterEach, expect, it, vi } from "vitest";
import { makeCanvas2DContext } from "../src/canvas2d.js";
import { getInternalState } from "../src/internal-state.js";
import { canvas2dCache } from "../src/registries.js";

const batches = vi.hoisted(() => [] as string[]);
const held = vi.hoisted(() => ({ release: () => {} }));
const internals = vi.hoisted(() => ({
  demandFontOutlines: () => new Promise<void>((resolve) => (held.release = resolve)),
}));
const pixels = vi.hoisted(() => new Uint8Array([255, 0, 0, 255]));

vi.mock("../src/internals.js", () => ({ ksInternals: internals }));
vi.mock("../src/state.js", async (original) => ({
  ...(await original<typeof import("../src/state.js")>()),
  dom: {
    canvasApplyOps: (_id: number, json: string) => (batches.push(json), 1),
    canvasFlush: () => 1,
    canvasGetImageData: () => pixels,
    canvasIsOriginClean: () => true,
    canvasPutImageData: () => {},
    nodeInfo: () => ({ localName: "canvas", attributes: [] }),
    parentId: () => -1,
  },
}));

afterEach(async () => {
  held.release();
  await Promise.resolve();
  vi.clearAllTimers();
  vi.useRealTimers();
  getInternalState().pendingCanvasPushes.clear();
  canvas2dCache.delete(1);
  batches.length = 0;
});

it("forces held draw batches before synchronous getImageData readback", () => {
  vi.useFakeTimers();
  const canvas = { _id: 1, width: 40, height: 40, isConnected: true };
  canvas2dCache.set(1, { deref: () => canvas });
  const ctx = makeCanvas2DContext(canvas);
  ctx.fillRect(0, 0, 10, 10);
  ctx.fillText("A", 20, 20);

  // The async paint push still holds a batch with text while font outlines upgrade.
  ctx.__ksConnectedPush();
  expect(batches).toEqual([]);

  const image = ctx.getImageData(0, 0, 1, 1);
  const data: unknown = Reflect.get(image, "data");
  if (!(data instanceof Uint8ClampedArray)) throw new Error("ImageData has no byte data");
  expect(batches).toHaveLength(1);
  const ops = JSON.parse(batches[0]) as Array<{ o: string }>;
  const names = ops.map((op) => op.o);
  expect(names.indexOf("fillRect")).toBeGreaterThan(names.indexOf("resize"));
  expect(names.indexOf("fillText")).toBeGreaterThan(names.indexOf("fillRect"));
  expect(Array.from(data)).toEqual([255, 0, 0, 255]);
});

it("keeps non-Latin text held on readback until font outlines arrive", async () => {
  vi.useFakeTimers();
  const canvas = { _id: 1, width: 40, height: 40, isConnected: true };
  canvas2dCache.set(1, { deref: () => canvas });
  const ctx = makeCanvas2DContext(canvas);
  ctx.fillRect(0, 0, 10, 10);
  ctx.fillText("漢", 20, 20);

  ctx.__ksConnectedPush();
  expect(batches).toEqual([]);

  ctx.getImageData(0, 0, 1, 1);
  expect(batches).toHaveLength(1);
  const flushed = JSON.parse(batches[0]) as Array<{ o: string }>;
  const flushedNames = flushed.map((op) => op.o);
  expect(flushedNames).toContain("fillRect");
  expect(flushedNames).not.toContain("fillText");

  held.release();
  await Promise.resolve();
  expect(batches).toHaveLength(2);
  const replayed = JSON.parse(batches[1]) as Array<{ o: string; s?: string }>;
  expect(replayed.map((op) => op.o)).toContain("fillText");
  expect(replayed.some((op) => op.o === "fillText" && op.s === "漢")).toBe(true);
});
