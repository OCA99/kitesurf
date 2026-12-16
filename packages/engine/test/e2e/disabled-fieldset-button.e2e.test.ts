// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

// A disabled fieldset disables the controls in it, except in its first legend, so a submit button
// there does not submit (HTML "disabled", WPT button-click-submits.html).
const PAGE = `<!doctype html><style>body{margin:0}</style>
<form id=f><fieldset disabled style="margin:0;padding:0;border:0">
  <legend><button name=legend value=v id=legend-button>in legend</button></legend>
  <button name=inner value=v id=inner style="position:absolute;left:10px;top:40px;width:80px;height:30px">go</button>
</fieldset></form>
<script>
  window.submits = [];
  document.getElementById("f").addEventListener("submit", (e) => {
    e.preventDefault();
    submits.push(e.submitter ? e.submitter.id : "none");
  });
</script>`;

test("a button in a disabled fieldset does not submit", async ({ page, cdpSession }) => {
  await setContent(page, PAGE);
  const submitsAfter = (script: string) =>
    page.evaluate(`(() => { submits.length = 0; ${script}; return [...submits]; })()`);
  expect(await submitsAfter(`document.getElementById("inner").click()`)).toEqual([]);
  expect(
    await submitsAfter(`document.getElementById("inner").dispatchEvent(
      new MouseEvent("click", { bubbles: true, cancelable: true }))`),
  ).toEqual([]);
  expect(await submitsAfter(`document.getElementById("legend-button").click()`)).toEqual([
    "legend-button",
  ]);

  await page.evaluate(`submits.length = 0`);
  for (const type of ["mousePressed", "mouseReleased"] as const) {
    await cdpSession.send("Input.dispatchMouseEvent", {
      type,
      x: 50,
      y: 55,
      button: "left",
      clickCount: 1,
    });
  }
  await new Promise((r) => setTimeout(r, 300));
  expect(await page.evaluate(`[...submits]`)).toEqual([]);
}, 60_000);

test("a pointer click on a button in a disabled fieldset's legend submits", async ({
  page,
  cdpSession,
}) => {
  await setContent(page, PAGE);
  await page.evaluate(`submits.length = 0`);
  const box = await page.evaluate(() => {
    const rect = document.getElementById("legend-button")!.getBoundingClientRect();
    return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
  });
  for (const type of ["mousePressed", "mouseReleased"] as const) {
    await cdpSession.send("Input.dispatchMouseEvent", {
      type,
      ...box,
      button: "left",
      clickCount: 1,
    });
  }
  await new Promise((r) => setTimeout(r, 300));
  expect(await page.evaluate(`[...submits]`)).toEqual(["legend-button"]);
}, 60_000);
