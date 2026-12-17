// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { bbox, decodePng } from "./png";

const FIXTURE = "https://ks.invalid/__fixtures/svg-author-webfont.html";

test("an author @font-face webfont paints outlined SVG text on an outline page", async ({
  page,
}) => {
  await page.setViewport({ width: 600, height: 160 });
  await page.goto(FIXTURE, { waitUntil: "domcontentloaded", timeout: 30000 });
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const probe = document.getElementById("probe");
          const fallback = document.getElementById("fb");
          if (!probe || !fallback) throw new Error("missing webfont probe");
          return Math.abs(
            probe.getBoundingClientRect().width - fallback.getBoundingClientRect().width,
          );
        }),
      { timeout: 20_000 },
    )
    .toBeGreaterThan(20);

  await page.evaluate(() => {
    document.getElementById("author")?.setAttribute("font-family", "KsSvgBungee, sans-serif");
    document.getElementById("fallback")?.setAttribute("font-family", "sans-serif");
  });
  await new Promise((r) => setTimeout(r, 300));
  const png = await decodePng(new Uint8Array(await page.screenshot({ type: "png" })));
  const author = bbox(png, 0, 70, (r, g, b) => r > 150 && g < 100 && b < 100);
  const fallback = bbox(png, 70, 140, (r, g, b) => r < 100 && g < 100 && b < 100);
  expect(author, "no red author webfont ink in SVG text").not.toBeNull();
  expect(fallback, "no black fallback ink in SVG text").not.toBeNull();
  if (!author || !fallback) throw new Error("unreachable");
  expect(Math.abs(author.w - fallback.w), JSON.stringify({ author, fallback })).toBeGreaterThan(10);
});
