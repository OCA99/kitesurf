// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// A boa typed array reaches V8 as the bridge's proxy, which jsg's decode rejected;
// protobuf runtimes decode descriptors from boa-built bytes.
import { expect, test } from "./harness";
import { setContent } from "./set-content";

test("TextDecoder.decode reads boa-built buffer sources", async ({ page }) => {
  await setContent(page, "<!doctype html><title>t</title>");
  const decoded = await page.evaluate(() => {
    const bytes = new Uint8Array([0, 104, 105, 0]);
    const decoder = new TextDecoder();
    return [
      decoder.decode(new Uint8Array([104, 105])),
      decoder.decode(bytes.subarray(1, 3)),
      decoder.decode(new DataView(bytes.buffer, 1, 2)),
      decoder.decode(new Uint8Array([104, 105]).buffer),
      decoder.decode(new Uint16Array([0x6968])),
      decoder.decode(new TextEncoder().encode("v8")),
    ];
  });
  expect(decoded).toEqual(["hi", "hi", "hi", "hi", "hi", "v8"]);
}, 60_000);

test("typed arrays and DataView alias a native image or Blob buffer", async ({ page }) => {
  await setContent(page, "<!doctype html><title>buffer</title>");
  const result = await page.evaluate(async () => {
    const ctx = new OffscreenCanvas(120, 120).getContext("2d");
    if (!ctx) throw Error("No 2D context");
    ctx.fillStyle = "rgb(233,184,108)";
    ctx.fillRect(0, 0, 120, 120);
    const data = ctx.getImageData(0, 0, 120, 120).data;
    const words = new Uint32Array(data.buffer);
    if (words[0] === undefined || words[1] === undefined) throw Error("Image words missing");
    const alpha = words[0] >>> 24;
    const view = new DataView(data.buffer, 4, 4);
    view.setUint8(3, 77);
    const first = new Uint8Array(data.buffer, 4, 4);
    first[0] = 121;
    const blob = await new Blob(["abc"]).arrayBuffer();
    const bytes = new DataView(blob);
    const decoded = bytes.getUint8(1);
    let invalid = false;
    try {
      new Uint32Array(data.buffer, 1);
    } catch (e) {
      invalid = e instanceof RangeError;
    }
    return [
      words.length,
      alpha,
      words[1] >>> 24,
      data[7],
      view.getUint8(0),
      first.buffer === data.buffer,
      words instanceof Uint32Array,
      ArrayBuffer.isView(words),
      ArrayBuffer.isView(view),
      decoded,
      invalid,
    ];
  });
  expect(result).toEqual([14400, 255, 77, 77, 121, true, true, true, true, 98, true]);
});
