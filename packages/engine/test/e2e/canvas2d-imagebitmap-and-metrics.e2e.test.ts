// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { targetIdForSession } from "./connect";
import { expect, test } from "./harness";
import { setContent } from "./set-content";

const HTML = `<!doctype html><body><canvas id="c" width="8" height="8"></canvas></body>`;

test("createImageBitmap decodes a Blob and drawImage composites it", async ({ page }) => {
  await setContent(page, HTML);
  const out = (await page.evaluate(async () => {
    const source = document.createElement("canvas");
    source.width = 4;
    source.height = 4;
    const sourceContext = source.getContext("2d");
    if (!sourceContext) throw new Error("source 2D context is unavailable");
    sourceContext.fillStyle = "#ff0000";
    sourceContext.fillRect(0, 0, 4, 4);
    const blob = await new Promise<Blob | null>((resolve) => source.toBlob(resolve, "image/png"));
    if (!blob) throw new Error("toBlob produced no blob");

    const bitmap = await createImageBitmap(blob);
    const dest = document.getElementById("c");
    if (!(dest instanceof HTMLCanvasElement)) throw new Error("destination canvas is missing");
    const context = dest.getContext("2d");
    if (!context) throw new Error("destination 2D context is unavailable");

    context.fillStyle = "#0000ff";
    context.fillRect(0, 0, 8, 8);
    context.globalCompositeOperation = "source-in";
    context.drawImage(bitmap, 0, 0);
    const composited = Array.from(context.getImageData(1, 1, 1, 1).data);

    Reflect.set(context, "globalCompositeOperation", "clear");
    context.drawImage(bitmap, 0, 0);
    const cleared = Array.from(context.getImageData(1, 1, 1, 1).data);

    return {
      width: bitmap.width,
      height: bitmap.height,
      isImageBitmap: bitmap instanceof ImageBitmap,
      blobType: blob.type,
      composited,
      cleared,
    };
  })) as Record<string, unknown>;

  expect(out.width).toBe(4);
  expect(out.height).toBe(4);
  expect(out.isImageBitmap).toBe(true);
  expect(out.blobType).toBe("image/png");
  expect(out.composited).toEqual([255, 0, 0, 255]);
  expect(out.cleared).toEqual([0, 0, 0, 0]);
}, 120_000);

test("createImageBitmap crops, pads out-of-bounds regions, and rejects a zero crop", async ({
  page,
}) => {
  await setContent(page, HTML);
  const out = (await page.evaluate(async () => {
    const source = document.createElement("canvas");
    source.width = 4;
    source.height = 4;
    const sourceContext = source.getContext("2d");
    if (!sourceContext) throw new Error("source 2D context is unavailable");
    sourceContext.fillStyle = "#ff0000";
    sourceContext.fillRect(0, 0, 2, 2);
    sourceContext.fillStyle = "#00ff00";
    sourceContext.fillRect(2, 0, 2, 2);

    const cropped = await createImageBitmap(source, 2, 0, 2, 2);
    const padded = await createImageBitmap(source, -2, -2, 4, 4);

    const read = (bitmap: ImageBitmap, x: number, y: number) => {
      const canvas = document.createElement("canvas");
      canvas.width = bitmap.width;
      canvas.height = bitmap.height;
      const context = canvas.getContext("2d");
      if (!context) throw new Error("read 2D context is unavailable");
      context.drawImage(bitmap, 0, 0);
      return Array.from(context.getImageData(x, y, 1, 1).data);
    };

    let zeroCrop = "";
    try {
      await createImageBitmap(source, 0, 0, 0, 4);
    } catch (error) {
      zeroCrop = error instanceof Error ? error.name : String(error);
    }

    const context = document.getElementById("c");
    if (!(context instanceof HTMLCanvasElement)) throw new Error("canvas is missing");
    const ctx = context.getContext("2d");
    if (!ctx) throw new Error("2D context is unavailable");

    const sized = ctx.createImageData(10.01, 10.99);
    const negative = ctx.createImageData(-10.01, -10.99);
    const fresh = ctx.createImageData(1, 1);
    let nullType = "";
    try {
      Reflect.apply(ctx.createImageData, ctx, [null]);
    } catch (error) {
      nullType = error instanceof Error ? error.name : String(error);
    }
    let zeroSize = "";
    try {
      ctx.createImageData(0, 10);
    } catch (error) {
      zeroSize = error instanceof Error ? error.name : String(error);
    }
    let nonFinite = "";
    try {
      ctx.createImageData(Infinity, 10);
    } catch (error) {
      nonFinite = error instanceof Error ? error.name : String(error);
    }

    return {
      croppedSize: [cropped.width, cropped.height],
      croppedPixel: read(cropped, 0, 0),
      paddedSize: [padded.width, padded.height],
      paddedCorner: read(padded, 0, 0),
      paddedSource: read(padded, 2, 2),
      zeroCrop,
      sizedSize: [sized.width, sized.height],
      negativeSize: [negative.width, negative.height],
      freshSize: [fresh.width, fresh.height],
      freshLength: fresh.data.length,
      nullType,
      zeroSize,
      nonFinite,
    };
  })) as Record<string, unknown>;

  expect(out.croppedSize).toEqual([2, 2]);
  expect(out.croppedPixel).toEqual([0, 255, 0, 255]);
  expect(out.paddedSize).toEqual([4, 4]);
  expect(out.paddedCorner).toEqual([0, 0, 0, 0]);
  expect(out.paddedSource).toEqual([255, 0, 0, 255]);
  expect(out.zeroCrop).toBe("RangeError");
  expect(out.sizedSize).toEqual([10, 10]);
  expect(out.negativeSize).toEqual([10, 10]);
  expect(out.freshSize).toEqual([1, 1]);
  expect(out.freshLength).toBe(4);
  expect(out.nullType).toBe("TypeError");
  expect(out.zeroSize).toBe("IndexSizeError");
  expect(out.nonFinite).toBe("TypeError");
}, 120_000);

test("createPattern accepts an SVG image element and returns null while undecodable", async ({
  page,
}) => {
  await setContent(page, HTML);
  const out = (await page.evaluate(() => {
    const canvas = document.getElementById("c");
    if (!(canvas instanceof HTMLCanvasElement)) throw new Error("canvas is missing");
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("2D context is unavailable");

    // SVGImageElement is a CanvasImageSource even when it has no image data.
    const svgImage = document.createElementNS("http://www.w3.org/2000/svg", "image");
    const pattern = Reflect.apply(ctx.createPattern, ctx, [svgImage, "repeat"]);

    // Negative control: a non-CanvasImageSource still throws.
    let divType = "";
    try {
      Reflect.apply(ctx.createPattern, ctx, [document.createElement("div"), "repeat"]);
    } catch (error) {
      divType = error instanceof Error ? error.name : String(error);
    }

    return { pattern, divType };
  })) as Record<string, unknown>;

  expect(out.pattern).toBe(null);
  expect(out.divType).toBe("TypeError");
}, 120_000);

test("canvas accepts line height separators from computed fonts", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><p style="font:24px/32px sans-serif">text</p><script>
    const ctx=document.createElement("canvas").getContext("2d")
    const computed=getComputedStyle(document.querySelector("p")).font
    window.result=[computed,"24px/ 32px sans-serif","24px /32px sans-serif","24px/32px sans-serif","24px / 1.5 sans-serif","24px / invalid sans-serif"].map(value=>{
      ctx.font="10px sans-serif"
      ctx.font=value
      return ctx.font
    })
  </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual([
    "24px sans-serif",
    "24px sans-serif",
    "24px sans-serif",
    "24px sans-serif",
    "24px sans-serif",
    "10px sans-serif",
  ]);
});

test("repeated image snapshots release their temporary canvas pixels", async ({ page }) => {
  await setContent(page, HTML);
  await page.evaluate(async () => {
    const source = document.createElement("canvas");
    source.width = source.height = 512;
    const context = source.getContext("2d");
    if (!context) throw new Error("source context is missing");
    context.fillStyle = "#ff0000";
    context.fillRect(0, 0, 512, 512);
    const image = document.createElement("img");
    document.body.appendChild(image);
    image.src = source.toDataURL();
    await image.decode();
    (await createImageBitmap(image)).close();
  });
  const session = await page.createCDPSession();
  try {
    const targetId = await targetIdForSession(session);
    const liveBytes = async () => {
      const stats = await session.send("Kitesurf.getMemoryStats", { targetId });
      const bytes = stats.bridge?.swapAlloc?.liveBytes;
      if (typeof bytes !== "number") throw new Error("missing allocator statistics");
      return bytes;
    };
    const before = await liveBytes();
    const pixel = await page.evaluate(async () => {
      const image = document.querySelector("img");
      const context = document.querySelector("canvas")?.getContext("2d");
      if (!image || !context) throw new Error("missing image or context");
      for (let i = 0; i < 12; i++) {
        const bitmap = await createImageBitmap(image, { resizeWidth: 8, resizeHeight: 8 });
        context.drawImage(bitmap, 0, 0);
        context.getImageData(0, 0, 1, 1);
        bitmap.close();
      }
      return Array.from(context.getImageData(0, 0, 1, 1).data);
    });
    expect(pixel).toEqual([255, 0, 0, 255]);
    // Each source-sized surface is 1 MiB. Allow space for wrappers and drawing commands.
    expect((await liveBytes()) - before).toBeLessThan(4 * 1024 * 1024);
  } finally {
    await session.detach();
  }
}, 120_000);
