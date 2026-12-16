// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { DomHandle, initSync } from "../packages/core/pkg/kitesurf_core.js";

const wasmPath = fileURLToPath(
  new URL("../packages/core/pkg/kitesurf_core_bg.wasm", import.meta.url),
);
const dtsPath = fileURLToPath(new URL("../packages/core/pkg/kitesurf_core.d.ts", import.meta.url));

const wasmExports = initSync({ module: await readFile(wasmPath) });

function makeDoc() {
  const items = Array.from({ length: 64 }, (_, i) => `<p id="p${i}">item ${i} payload</p>`).join(
    "",
  );
  const dom = new DomHandle(
    `<!doctype html><style>p { width: 100px; height: 20px; background: #ccc; }</style><div>${items}</div>`,
    "https://example.test/",
  );
  dom.setViewport(800, 600);
  dom.resolveLayout();
  return dom;
}

test("return_into borrowed slice supports omitted out, scratch buffers, callbacks, and fallbacks", () => {
  const dom = makeDoc();
  try {
    const refBytes = dom.outerHTMLBytes(0, "", "");
    let expected;
    try {
      expected = refBytes.nextChunk(refBytes.byteLength);
      assert.equal(expected.byteLength, refBytes.byteLength);
      assert.ok(expected.byteLength > 512);
    } finally {
      refBytes.free();
    }

    // Null out falls back to a fresh copy.
    const nullBytes = dom.outerHTMLBytes(0, "", "");
    try {
      const got = nullBytes.nextChunk(nullBytes.byteLength, null);
      assert.deepEqual(got, expected);
    } finally {
      nullBytes.free();
    }

    // Exact-size and oversized scratch Uint8Array reuse the caller's ArrayBuffer.
    const scratchBytes = dom.outerHTMLBytes(0, "", "");
    try {
      const exact = new Uint8Array(64);
      const first = scratchBytes.nextChunk(64, exact);
      assert.equal(first, exact);
      assert.deepEqual(first, expected.subarray(0, 64));

      const larger = new Uint8Array(256);
      const second = scratchBytes.nextChunk(100, larger);
      assert.equal(second.buffer, larger.buffer);
      assert.equal(second.byteOffset, 0);
      assert.equal(second.byteLength, 100);
      assert.deepEqual(second, expected.subarray(64, 164));

      // Too-small scratch falls back to a fresh copy instead of throwing.
      const tooSmall = new Uint8Array(8);
      const third = scratchBytes.nextChunk(64, tooSmall);
      assert.notEqual(third.buffer, tooSmall.buffer);
      assert.deepEqual(third, expected.subarray(164, 228));
    } finally {
      scratchBytes.free();
    }

    // Allocator callback handles exact, oversized, too-small, and null returns.
    const cbBytes = dom.outerHTMLBytes(0, "", "");
    try {
      let seenLen = -1;
      const pool = new Uint8Array(512);
      const first = cbBytes.nextChunk(120, (len) => {
        seenLen = len;
        return pool;
      });
      assert.equal(seenLen, 120);
      assert.equal(first.buffer, pool.buffer);
      assert.equal(first.byteLength, 120);
      assert.deepEqual(first, expected.subarray(0, 120));

      const shortDst = new Uint8Array(4);
      const second = cbBytes.nextChunk(64, () => shortDst);
      assert.notEqual(second.buffer, shortDst.buffer);
      assert.deepEqual(second, expected.subarray(120, 184));

      const third = cbBytes.nextChunk(64, () => undefined);
      assert.deepEqual(third, expected.subarray(184, 248));
    } finally {
      cbBytes.free();
    }

    // Reusing one scratch buffer across consecutive nextChunk calls until EOF.
    const loopedBytes = dom.outerHTMLBytes(0, "", "");
    try {
      const scratch = new Uint8Array(256);
      const collected = [];
      for (;;) {
        const chunk = loopedBytes.nextChunk(256, scratch);
        if (chunk.byteLength === 0) break;
        assert.equal(chunk.buffer, scratch.buffer);
        collected.push(chunk.slice());
      }
      const joined = new Uint8Array(collected.reduce((n, c) => n + c.byteLength, 0));
      let offset = 0;
      for (const c of collected) {
        joined.set(c, offset);
        offset += c.byteLength;
      }
      assert.deepEqual(joined, expected);
    } finally {
      loopedBytes.free();
    }
  } finally {
    dom.free();
  }
});

test("return_into owned Vec copies into caller buffer and frees wasm memory on throw", () => {
  const dom = makeDoc();
  try {
    const baseline = dom.renderSceneRaw(0, 0, 0, 0, false, false);
    assert.ok(baseline.byteLength > 0);

    // Direct buffer reuse.
    const big = new Uint8Array(baseline.byteLength + 128);
    const intoBuf = dom.renderSceneRaw(0, 0, 0, 0, false, false, big);
    assert.equal(intoBuf.buffer, big.buffer);
    assert.equal(intoBuf.byteLength, baseline.byteLength);
    assert.deepEqual(intoBuf, baseline);

    // Allocator callback with oversized buffer.
    let allocLen = -1;
    const pool = new ArrayBuffer(baseline.byteLength + 64);
    const intoCb = dom.renderSceneRaw(0, 0, 0, 0, false, false, (len) => {
      allocLen = len;
      return new Uint8Array(pool, 0, len + 32);
    });
    assert.equal(allocLen, baseline.byteLength);
    assert.equal(intoCb.buffer, pool);
    assert.equal(intoCb.byteLength, baseline.byteLength);
    assert.deepEqual(intoCb, baseline);

    // Allocator callback returning a too-small buffer falls back to a fresh copy.
    const tiny = new Uint8Array(1);
    const fallback = dom.renderSceneRaw(0, 0, 0, 0, false, false, () => tiny);
    assert.notEqual(fallback.buffer, tiny.buffer);
    assert.deepEqual(fallback, baseline);

    // Throwing callback must still run the generated `finally` wasm free.
    // Run enough iterations that leaking every scene would exceed the entire current
    // linear memory size, guaranteeing page growth if `finally` free were omitted.
    const boom = new Error("allocator boom");
    const memBefore = wasmExports.memory.buffer.byteLength;
    const iterations = Math.max(64, Math.ceil((memBefore + 1024 * 1024) / baseline.byteLength));
    for (let i = 0; i < iterations; i++) {
      assert.throws(
        () =>
          dom.renderSceneRaw(0, 0, 0, 0, false, false, () => {
            throw boom;
          }),
        (err) => err === boom,
      );
    }
    const memAfter = wasmExports.memory.buffer.byteLength;
    assert.ok(
      memAfter - memBefore <= 256 * 1024,
      `wasm memory grew by ${memAfter - memBefore} bytes after ${iterations} throwing callbacks (scene=${baseline.byteLength}B)`,
    );
  } finally {
    dom.free();
  }
});

test("generated .d.ts exposes optional return_into parameter", async () => {
  const dts = await readFile(dtsPath, "utf8");
  assert.match(
    dts,
    /nextChunk\(max: number, out\?: Uint8Array \| \(\(length: number\) => Uint8Array\)\): Uint8Array;/,
  );
  assert.match(
    dts,
    /renderSceneRaw\([^)]*, out\?: Uint8Array \| \(\(length: number\) => Uint8Array\)\): Uint8Array;/,
  );
});
