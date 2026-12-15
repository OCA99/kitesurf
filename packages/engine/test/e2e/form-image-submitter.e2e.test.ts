// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import type { CDPSession } from "@cloudflare/puppeteer";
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

// A user's click selects the coordinate relative to the image's content box, as Chrome does.
const IMAGE_BOX = "position:absolute;left:30px;top:40px;width:20px;height:20px;margin:0";

async function clickAt(cdpSession: CDPSession, x: number, y: number): Promise<void> {
  for (const type of ["mousePressed", "mouseReleased"] as const) {
    await cdpSession.send("Input.dispatchMouseEvent", {
      type,
      x,
      y,
      button: "left",
      clickCount: 1,
    });
  }
}

test("a click on an image submitter sends the coordinate it selected", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form method=GET action="${LANDING}"><input type=hidden name=q value=x>
      <input type=image name=go alt=go style="${IMAGE_BOX};border:0;padding:0">
    </form>`,
  );
  await clickAt(cdpSession, 35, 47);
  const want = `${LANDING}?q=x&go.x=5&go.y=7`;
  expect(await waitForUrl(() => page.evaluate("location.href") as Promise<string>, want)).toBe(
    want,
  );
}, 60_000);

// Chrome selects the click's offsetX/offsetY, which start at the padding box, inside the border.
test("the selected coordinate starts at the image's padding box", async ({ page, cdpSession }) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form method=GET action="${LANDING}">
      <input type=image name=go alt=go style="${IMAGE_BOX};border:3px solid red;padding:2px">
    </form>`,
  );
  await clickAt(cdpSession, 39, 51);
  const want = `${LANDING}?go.x=6&go.y=8`;
  expect(await waitForUrl(() => page.evaluate("location.href") as Promise<string>, want)).toBe(
    want,
  );
}, 60_000);

test("the selected coordinate is relative to the image on a scrolled page", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0;height:3000px}</style>
    <form method=GET action="${LANDING}">
      <input type=image name=go alt=go
        style="position:absolute;left:30px;top:1040px;width:20px;height:20px;border:0;padding:0">
    </form>`,
  );
  await page.evaluate(() => scrollTo(0, 1000));
  await clickAt(cdpSession, 35, 47);
  const want = `${LANDING}?go.x=5&go.y=7`;
  expect(await waitForUrl(() => page.evaluate("location.href") as Promise<string>, want)).toBe(
    want,
  );
}, 60_000);

test("an image keeps its selected coordinate until the next activation", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form id=f><input type=image name=go alt=go style="${IMAGE_BOX};border:0;padding:0"></form>
    <script>document.getElementById("f").addEventListener("submit", (e) => e.preventDefault())</script>`,
  );
  await clickAt(cdpSession, 35, 47);
  const entries = () =>
    page.evaluate(() => {
      const form = document.getElementById("f") as HTMLFormElement;
      const image = form.querySelector("input") as HTMLInputElement;
      return [...new FormData(form, image)].map((e) => e.join("=")).join("&");
    });
  expect(await entries()).toBe("go.x=5&go.y=7");
  // click() has no pointer position, so it selects (0, 0).
  await page.evaluate(() => document.querySelector("input")!.click());
  expect(await entries()).toBe("go.x=0&go.y=0");
}, 60_000);

test("the selected coordinate maps through the image's scale", async ({ page, cdpSession }) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form method=GET action="${LANDING}">
      <input type=image name=go alt=go
        style="${IMAGE_BOX};border:0;padding:0;transform:scale(2);transform-origin:0 0">
    </form>`,
  );
  await clickAt(cdpSession, 40, 54);
  const want = `${LANDING}?go.x=5&go.y=7`;
  expect(await waitForUrl(() => page.evaluate("location.href") as Promise<string>, want)).toBe(
    want,
  );
}, 60_000);

// Chrome ignores the activation of a formless or disabled image button, and a type change drops
// the coordinate with the image input type.
test("a formless activation keeps the coordinate and a type change drops it", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form id=f><input type=image name=go alt=go id=img style="${IMAGE_BOX};border:0;padding:0"></form>
    <script>document.getElementById("f").addEventListener("submit", (e) => e.preventDefault())</script>`,
  );
  await clickAt(cdpSession, 35, 47);
  const entries = () =>
    page.evaluate(() => {
      const form = document.getElementById("f") as HTMLFormElement;
      const image = document.getElementById("img") as HTMLInputElement;
      return [...new FormData(form, image)].map((e) => e.join("=")).join("&");
    });
  expect(await entries()).toBe("go.x=5&go.y=7");
  await page.evaluate(() => {
    const image = document.getElementById("img") as HTMLInputElement;
    document.body.appendChild(image);
    image.click();
    document.getElementById("f")!.appendChild(image);
  });
  expect(await entries()).toBe("go.x=5&go.y=7");
  await page.evaluate(() => {
    const image = document.getElementById("img") as HTMLInputElement;
    image.type = "text";
    image.type = "image";
  });
  expect(await entries()).toBe("go.x=0&go.y=0");
}, 60_000);

test("implicit submission through an image default button selects (0, 0)", async ({
  page,
  cdpSession,
}) => {
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form method=GET action="${LANDING}"><input name=t id=t value=a>
      <input type=image name=go alt=go style="${IMAGE_BOX};top:80px;border:0;padding:0">
    </form>`,
  );
  await page.focus("#t");
  await cdpSession.send("Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "Enter",
    code: "Enter",
    windowsVirtualKeyCode: 13,
    text: "\r",
  });
  await cdpSession.send("Input.dispatchKeyEvent", {
    type: "keyUp",
    key: "Enter",
    code: "Enter",
    windowsVirtualKeyCode: 13,
  });
  const want = `${LANDING}?t=a&go.x=0&go.y=0`;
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
