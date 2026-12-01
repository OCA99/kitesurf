// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

const LANDING = "http://127.0.0.1:8787/__fixtures/navigation-landing.html";

// An image submitter's entries are name.x and name.y at the selected coordinate, or bare x and
// y with no name; the coordinate starts at (0, 0). HTML "Constructing the entry list".
test("an image submitter contributes its x and y entries, not its value", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><title>image submitter</title>
    <form id=f>
      <input type=hidden name=q value=x>
      <input type=image name=go value=go-value alt=go>
      <button type=submit name=go-btn value=v>Search</button>
    </form>`,
  );
  const state = await page.evaluate(() => {
    const form = document.getElementById("f") as HTMLFormElement;
    const image = form.querySelector("input[type=image]") as HTMLInputElement;
    return {
      withImageSubmitter: [...new FormData(form, image)].map((e) => e.join("=")),
      withoutSubmitter: [...new FormData(form)].map((e) => e.join("=")),
    };
  });
  expect(state).toEqual({
    withImageSubmitter: ["q=x", "go.x=0", "go.y=0"],
    withoutSubmitter: ["q=x"],
  });
}, 60_000);

test("an unnamed image submitter contributes bare x and y entries", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><title>unnamed image submitter</title>
    <form id=f>
      <input type=hidden name=q value=x>
      <input type=image alt=go>
    </form>`,
  );
  const entries = await page.evaluate(() => {
    const form = document.getElementById("f") as HTMLFormElement;
    const image = form.querySelector("input[type=image]") as HTMLInputElement;
    return [...new FormData(form, image)].map((e) => e.join("="));
  });
  expect(entries).toEqual(["q=x", "x=0", "y=0"]);
}, 60_000);

test("a GET form an image input submitted carries its x and y parameters", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><title>image submitter</title>
    <form id=f method=GET action="${LANDING}">
      <input type=hidden name=q value=x>
      <input type=image name=go alt=go>
    </form>`,
  );
  // Deferred, so the navigation does not destroy the context before this evaluate replies.
  await page.evaluate(() => {
    const form = document.getElementById("f") as HTMLFormElement;
    const image = form.querySelector("input[type=image]") as HTMLInputElement;
    setTimeout(() => form.requestSubmit(image), 50);
  });
  const want = `${LANDING}?q=x&go.x=0&go.y=0`;
  expect(await waitForUrl(() => page.evaluate("location.href") as Promise<string>, want)).toBe(
    want,
  );
}, 60_000);

async function waitForUrl(read: () => Promise<string>, want: string, ms = 15_000): Promise<string> {
  const deadline = Date.now() + ms;
  let last = "";
  while (Date.now() < deadline) {
    last = await read().catch((err: unknown) => `evaluate failed: ${String(err)}`);
    if (last === want) return last;
    await new Promise((r) => setTimeout(r, 200));
  }
  return last;
}
