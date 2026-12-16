// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";
import { bbox, decodePng } from "./png";

const isInk = (r: number, g: number, b: number) => r < 250 || g < 250 || b < 250;

// Chrome's UA sheet strips the generic input border, padding and background from an image
// button, so it draws no frame around its image.
test("an image button has no input border, padding or background", async ({ page }) => {
  await page.setViewport({ width: 200, height: 120 });
  await setContent(
    page,
    `<!doctype html><style>body{margin:0;background:#fff}</style>
    <input type=image alt="" style="position:absolute;left:30px;top:40px;width:20px;height:20px">`,
  );
  const style = await page.evaluate(() => {
    const input = document.querySelector("input")!;
    const cs = getComputedStyle(input);
    const rect = input.getBoundingClientRect();
    return {
      padding: cs.padding,
      borderLeftStyle: cs.borderLeftStyle,
      backgroundColor: cs.backgroundColor,
      cursor: cs.cursor,
      size: [rect.width, rect.height],
    };
  });
  expect(style).toEqual({
    padding: "0px",
    borderLeftStyle: "none",
    backgroundColor: "rgba(0, 0, 0, 0)",
    cursor: "pointer",
    size: [20, 20],
  });
  const png = await decodePng(new Uint8Array((await page.screenshot()) as Uint8Array));
  expect(bbox(png, 0, 120, isInk)).toBeNull();
}, 60_000);

// Without the input border and padding, the content box starts at the image's edge, so a click
// on a default-styled image button selects the same coordinate as in Chrome.
test("a click on a default-styled image button selects Chrome's coordinate", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form method=GET action="http://127.0.0.1:8787/__fixtures/navigation-landing.html">
      <input type=image name=go alt="" style="position:absolute;left:30px;top:40px;width:20px;height:20px">
    </form>`,
  );
  const size = await page.evaluate(() => {
    const rect = document.querySelector("input")!.getBoundingClientRect();
    return [rect.width, rect.height];
  });
  expect.soft(size).toEqual([20, 20]);
  for (const type of ["mousePressed", "mouseReleased"] as const) {
    await cdpSession.send("Input.dispatchMouseEvent", {
      type,
      x: 35,
      y: 47,
      button: "left",
      clickCount: 1,
    });
  }
  let query = "";
  for (let i = 0; i < 75 && !query.includes("go."); i++) {
    await new Promise((r) => setTimeout(r, 200));
    query = await (page.evaluate("location.search") as Promise<string>).catch(() => "");
  }
  expect(query).toBe("?go.x=5&go.y=7");
}, 60_000);
