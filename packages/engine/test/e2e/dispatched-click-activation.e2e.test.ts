// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

const LANDING = "http://127.0.0.1:8787/__fixtures/navigation-landing.html";

// Dispatching a click MouseEvent runs the activation behavior of its target, or with bubbles of
// the nearest ancestor that has one (DOM "dispatch"). The expectations match Chrome 159.
const IMAGE = `style="position:absolute;left:30px;top:40px;width:20px;height:20px;border:0;padding:0"`;

const PAGE = `<!doctype html><style>body{margin:0}</style>
<form id=submit-form><input type=hidden name=q value=x>
  <input type=submit name=s value=v id=submit>
  <button name=b value=v id=button><span id=span>x</span></button>
  <input type=submit id=disabled disabled>
</form>
<form id=image-form><input type=image name=go alt=go id=image ${IMAGE}></form>
<form id=reset-form><input name=r value=orig id=field><input type=reset id=reset></form>
<form id=nested-form>
  <button name=outer value=o><input type=button id=plain-button><a href="#frag" id=link>x</a></button>
</form>
<script>
  window.submits = [];
  for (const form of document.forms) {
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      const entries = [...new FormData(form, e.submitter)].map((p) => p.join("=")).join("&");
      submits.push(form.id + ":" + entries);
    });
  }
</script>`;

test("a dispatched click runs its target's activation behavior", async ({ page }) => {
  await setContent(page, PAGE);
  const run = (script: string) =>
    page.evaluate(`(() => {
      submits.length = 0;
      const returned = (() => { ${script} })();
      return { returned, submits: [...submits] };
    })()`);
  const click = (id: string, init = "bubbles: true, cancelable: true") =>
    `return document.getElementById("${id}").dispatchEvent(new MouseEvent("click", { ${init} }))`;

  expect(await run(click("submit"))).toEqual({
    returned: true,
    submits: ["submit-form:q=x&s=v"],
  });
  expect(
    await run(`return document.getElementById("submit").dispatchEvent(
      new PointerEvent("click", { bubbles: true, cancelable: true }))`),
  ).toEqual({ returned: true, submits: ["submit-form:q=x&s=v"] });
  // Only a click MouseEvent activates.
  expect(
    await run(`return document.getElementById("submit").dispatchEvent(
      new Event("click", { bubbles: true, cancelable: true }))`),
  ).toEqual({ returned: true, submits: [] });
  expect(
    await run(`return document.getElementById("submit").dispatchEvent(
      new MouseEvent("mouseup", { bubbles: true, cancelable: true }))`),
  ).toEqual({ returned: true, submits: [] });
  // A click on a button's child activates the button only if it bubbles.
  expect(await run(click("span"))).toEqual({ returned: true, submits: ["submit-form:q=x&b=v"] });
  expect(await run(click("span", "bubbles: false, cancelable: true"))).toEqual({
    returned: true,
    submits: [],
  });
  expect(
    await run(`const el = document.getElementById("submit");
      el.addEventListener("click", (e) => e.preventDefault(), { once: true });
      return el.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }))`),
  ).toEqual({ returned: false, submits: [] });
  expect(await run(click("disabled"))).toEqual({ returned: true, submits: [] });
  // An image button selects the event's position relative to its content box.
  expect(await run(click("image", "bubbles: true, clientX: 38, clientY: 49"))).toEqual({
    returned: true,
    submits: ["image-form:go.x=8&go.y=9"],
  });
  expect(await run(click("image"))).toEqual({
    returned: true,
    submits: ["image-form:go.x=-30&go.y=-40"],
  });
  expect(
    await run(`document.getElementById("field").value = "changed";
      document.getElementById("reset").dispatchEvent(
        new MouseEvent("click", { bubbles: true, cancelable: true }));
      return document.getElementById("field").value`),
  ).toEqual({ returned: "orig", submits: [] });
  // An input button has no activation behavior here, so the click reaches the outer button,
  // as in Chrome. A link ends the walk.
  expect(await run(click("plain-button"))).toEqual({
    returned: true,
    submits: ["nested-form:outer=o"],
  });
  expect(await run(click("link"))).toEqual({ returned: true, submits: [] });
  // click() still submits once, and click() on a button's child activates the button.
  expect(await run(`document.getElementById("submit").click()`)).toEqual({
    returned: undefined,
    submits: ["submit-form:q=x&s=v"],
  });
  expect(await run(`document.getElementById("span").click()`)).toEqual({
    returned: undefined,
    submits: ["submit-form:q=x&b=v"],
  });
}, 60_000);

test("a dispatched click on a submit button navigates the form", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><form action="${LANDING}"><input type=hidden name=q value=x>
      <input type=submit name=s value=v id=submit></form>`,
  );
  // Deferred, so the navigation does not destroy the context before this evaluate replies. A
  // loaded engine can still navigate first, which rejects the evaluate; the URL check decides.
  await page
    .evaluate(() => {
      setTimeout(() => {
        document
          .getElementById("submit")!
          .dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
      }, 50);
    })
    .catch(() => {});
  const want = `${LANDING}?q=x&s=v`;
  let href = "";
  for (let i = 0; i < 75 && href !== want; i++) {
    await new Promise((r) => setTimeout(r, 200));
    href = await (page.evaluate("location.href") as Promise<string>).catch(() => "");
  }
  expect(href).toBe(want);
}, 60_000);

// The activation walk follows the event path, as Chrome's EventDispatcher does: it starts at any
// node, stays in a shadow tree for a non-composed click, and passes no-op controls.
test("a dispatched click finds its activation target along the event path", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><form id=f><button name=o value=o id=outer><span id=host></span>
      <label id=bare>bare label</label></button><button name=t value=t id=texty>text</button></form>
    <form id=g><input type=image name=go alt=go id=img
      style="position:absolute;left:30px;top:80px;width:20px;height:20px;border:0;padding:0"></form>
    <script>
      window.submits = [];
      for (const form of document.forms) {
        form.addEventListener("submit", (e) => {
          e.preventDefault();
          submits.push([...new FormData(form, e.submitter)].map((p) => p.join("=")).join("&"));
        });
      }
      const root = document.getElementById("host").attachShadow({ mode: "open" });
      root.innerHTML = "<span id=inner>x</span>";
      const inner = document.createElement("button");
      inner.type = "button";
      inner.id = "type-button";
      document.getElementById("outer").appendChild(inner);
    </script>`,
  );
  const run = (script: string) =>
    page.evaluate(`(() => { submits.length = 0; ${script}; return [...submits]; })()`);
  const click = (init: string) => `new MouseEvent("click", { ${init} })`;
  const inner = `document.getElementById("host").shadowRoot.getElementById("inner")`;
  expect(
    await run(
      `document.getElementById("texty").firstChild.dispatchEvent(${click("bubbles: true")})`,
    ),
  ).toEqual(["t=t"]);
  expect(await run(`${inner}.dispatchEvent(${click("bubbles: true, composed: false")})`)).toEqual(
    [],
  );
  expect(await run(`${inner}.dispatchEvent(${click("bubbles: true, composed: true")})`)).toEqual([
    "o=o",
  ]);
  expect(
    await run(`document.getElementById("type-button").dispatchEvent(${click("bubbles: true")})`),
  ).toEqual(["o=o"]);
  expect(
    await run(`document.getElementById("bare").dispatchEvent(${click("bubbles: true")})`),
  ).toEqual(["o=o"]);
  // A disabled image button ignores the click and keeps the coordinate it selected before.
  expect(
    await run(`const img = document.getElementById("img");
      img.dispatchEvent(${click("bubbles: true, clientX: 38, clientY: 89")});
      img.disabled = true;
      img.dispatchEvent(${click("bubbles: true, clientX: 45, clientY: 95")});
      img.disabled = false;
      submits.push([...new FormData(img.form, img)].map((p) => p.join("=")).join("&"))`),
  ).toEqual(["go.x=8&go.y=9", "go.x=8&go.y=9"]);
}, 60_000);

test("a pointer click activates the same element as a dispatched click", async ({
  page,
  cdpSession,
}) => {
  const clickAt = async (x: number, y: number) => {
    for (const type of ["mousePressed", "mouseReleased"] as const) {
      await cdpSession.send("Input.dispatchMouseEvent", {
        type,
        x,
        y,
        button: "left",
        clickCount: 1,
      });
    }
  };
  await setContent(
    page,
    `<!doctype html><style>body{margin:0}</style>
    <form id=f><button name=o value=o style="position:absolute;left:0;top:0;width:200px;height:60px">
      <input type=button value=in style="position:absolute;left:10px;top:10px;width:60px;height:30px">
      <a style="position:absolute;left:100px;top:10px;width:60px;height:30px;display:block">a</a>
    </button></form>
    <form id=g><input type=image id=img name=go alt=go
      style="position:absolute;left:30px;top:100px;width:20px;height:20px;border:0;padding:0">
      <label for=img style="position:absolute;left:110px;top:100px;width:60px;height:20px">Label</label>
    </form>
    <script>
      window.submits = [];
      for (const form of document.forms) {
        form.addEventListener("submit", (e) => {
          e.preventDefault();
          submits.push([...new FormData(form, e.submitter)].map((p) => p.join("=")).join("&"));
        });
      }
    </script>`,
  );
  const submitsAfter = async (x: number, y: number) => {
    await page.evaluate(`submits.length = 0`);
    await clickAt(x, y);
    await new Promise((r) => setTimeout(r, 300));
    return page.evaluate(`[...submits]`);
  };
  // An input button and an href-less link do nothing, so the outer button submits, as in Chrome.
  expect(await submitsAfter(30, 20)).toEqual(["o=o"]);
  expect(await submitsAfter(120, 20)).toEqual(["o=o"]);
  // A label forwards its click's position: 120 - 30 and 107 - 100, as in Chrome.
  expect(await submitsAfter(120, 107)).toEqual(["go.x=90&go.y=7"]);
}, 60_000);
