// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Module failures, import attributes, text modules, and blob: dynamic imports. A failed module
// must reject its import (window `error`) instead of resolving to an empty module; a text module
// ignores its Content-Type; a typed module keeps its own cache slot; and a blob: URL imports the
// page's Blob until it is revoked.

import type { Page } from "@cloudflare/puppeteer";

import { expect, test } from "./harness";

const ORIGIN = "https://ks.invalid";
const LIB = "/__fixtures/module-registry-lib.js";
const CONFIG = "/__fixtures/module-registry-config.json";

const docUrl = (body: string): string => {
  const url = new URL(`${ORIGIN}/__fixtures/policy-doc.html`);
  url.searchParams.set("body", body);
  return url.toString();
};

async function settled(page: Page, expression: () => unknown): Promise<void> {
  await page.waitForFunction(expression, { timeout: 20_000 });
}

test("invalid import attributes reject the module and fire window error, not element error", async ({
  page,
}) => {
  await page.goto(
    docUrl(`<script>
  window.__log = [];
  window.__elementErrors = [];
  window.addEventListener("error", (event) => __log.push(event.error?.constructor?.name));
</script>
<script type="module" onerror="__elementErrors.push('unknown-key')">
  import ${JSON.stringify(LIB)} with { unsupportedKey: "value" };
</script>
<script type="module" onerror="__elementErrors.push('bad-type')">
  import ${JSON.stringify(LIB)} with { type: "notARealType" };
</script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => ((globalThis as { __log?: string[] }).__log ?? []).length >= 2);

  const result = await page.evaluate(() => ({
    log: (globalThis as { __log?: string[] }).__log ?? [],
    elementErrors: (globalThis as { __elementErrors?: string[] }).__elementErrors ?? [],
  }));
  expect(result.log).toEqual(["SyntaxError", "TypeError"]);
  expect(result.elementErrors).toEqual([]);
}, 60_000);

test("a module script that fails to fetch fires element error, not window error", async ({
  page,
}) => {
  await page.goto(
    docUrl(`<script>
  window.__windowErrors = 0;
  window.__events = [];
  window.addEventListener("error", () => __windowErrors++);
</script>
<script type="module" src="/__fixtures/module-missing-w9.js"
  onload="__events.push('load')" onerror="__events.push('error')"></script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => ((globalThis as { __events?: string[] }).__events ?? []).length >= 1);

  const result = await page.evaluate(() => ({
    events: (globalThis as { __events?: string[] }).__events ?? [],
    windowErrors: (globalThis as { __windowErrors?: number }).__windowErrors ?? 0,
  }));
  expect(result.events).toEqual(["error"]);
  expect(result.windowErrors).toBe(0);
}, 60_000);

test("consecutive module load errors run the first error listener's microtasks first", async ({
  page,
}) => {
  await page.goto(
    docUrl(`<script>
  window.__order = [];
  window.recordModuleError = (label) => {
    __order.push(label + "-start");
    Promise.resolve().then(() => __order.push(label + "-after"));
  };
</script>
<script type="module" src="/__fixtures/module-missing-w9-a.js"
  onerror="recordModuleError('a')"></script>
<script type="module" src="/__fixtures/module-missing-w9-b.js"
  onerror="recordModuleError('b')"></script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => ((globalThis as { __order?: string[] }).__order ?? []).length >= 4);

  const order = await page.evaluate(() => (globalThis as { __order?: string[] }).__order ?? []);
  expect(order).toEqual(["a-start", "a-after", "b-start", "b-after"]);
}, 60_000);

test("valid JavaScript and JSON modules still import cleanly", async ({ page }) => {
  await page.goto(
    docUrl(`<script>
  window.__windowErrors = 0;
  window.addEventListener("error", () => __windowErrors++);
</script>
<script type="module">
  import { lib } from ${JSON.stringify(LIB)};
  import config from ${JSON.stringify(CONFIG)} with { type: "json" };
  globalThis.__valid = { lib, greeting: config.greeting };
</script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => (globalThis as { __valid?: unknown }).__valid !== undefined);

  const result = await page.evaluate(() => ({
    valid: (globalThis as { __valid?: { lib?: string; greeting?: string } }).__valid,
    windowErrors: (globalThis as { __windowErrors?: number }).__windowErrors ?? 0,
  }));
  expect(result.valid?.lib).toContain("/__fixtures/module-registry-lib.js");
  expect(result.valid?.greeting).toBe("hello");
  expect(result.windowErrors).toBe(0);
}, 60_000);

test("a text module ignores its Content-Type and keeps one namespace across imports", async ({
  page,
}) => {
  const textUrl = "/__fixtures/policy-script.js?ct=text/plain&tag=w9-text";
  await page.goto(
    docUrl(`<script type="module">
  import configText from ${JSON.stringify(CONFIG)} with { type: "text" };
  const first = await import(${JSON.stringify(textUrl)}, { with: { type: "text" } });
  const second = await import(${JSON.stringify(textUrl)}, { with: { type: "text" } });
  globalThis.__text = {
    config: JSON.parse(configText),
    dynamic: first.default,
    same: first === second,
  };
</script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => (globalThis as { __text?: unknown }).__text !== undefined);

  const result = await page.evaluate(
    () =>
      (
        globalThis as {
          __text?: { config?: { greeting?: string }; dynamic?: string; same?: boolean };
        }
      ).__text,
  );
  expect(result?.config?.greeting).toBe("hello");
  expect(result?.dynamic).toContain("w9-text");
  expect(result?.same).toBe(true);
}, 60_000);

test("a failed untyped import does not poison the same specifier's text import", async ({
  page,
}) => {
  const textUrl = "/__fixtures/policy-script.js?ct=text/plain&tag=w9-repeated";
  await page.goto(
    docUrl(`<script>
  (async () => {
    const url = ${JSON.stringify(textUrl)};
    let untypedError = null;
    try {
      await import(url);
    } catch (error) {
      untypedError = error?.constructor?.name ?? String(error);
    }
    const first = await import(url, { with: { type: "text" } });
    const second = await import(url, { with: { type: "text" } });
    globalThis.__repeated = {
      untypedError,
      text: first.default,
      same: first === second,
    };
  })();
</script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => (globalThis as { __repeated?: unknown }).__repeated !== undefined);

  const result = await page.evaluate(
    () =>
      (
        globalThis as {
          __repeated?: { untypedError?: string; text?: string; same?: boolean };
        }
      ).__repeated,
  );
  expect(result?.untypedError).toBe("TypeError");
  expect(result?.text).toContain("w9-repeated");
  expect(result?.same).toBe(true);
}, 60_000);

test("blob: URLs import by identity, distinguish URLs, and reject once revoked", async ({
  page,
}) => {
  await page.goto(
    docUrl(`<script>
  (async () => {
    const source = 'export const foo = "bar";';
    const make = (text) => URL.createObjectURL(new Blob([text], { type: "text/javascript" }));

    const url = make(source);
    const first = await import(url);
    const second = await import(url);
    const otherUrl = make(source);
    const other = await import(otherUrl);

    const revoked = make(source);
    URL.revokeObjectURL(revoked);
    let revokedError = null;
    try {
      await import(revoked);
    } catch (error) {
      revokedError = error?.constructor?.name ?? String(error);
    }

    const cachedRevoked = make(source);
    const cachedFirst = await import(cachedRevoked);
    URL.revokeObjectURL(cachedRevoked);
    const cachedSecond = await import(cachedRevoked);

    const immediate = make(source);
    const pending = import(immediate);
    URL.revokeObjectURL(immediate);
    const immediateModule = await pending;

    globalThis.__blob = {
      foo: first.foo,
      same: first === second,
      different: first !== other,
      revokedError,
      cachedSame: cachedFirst === cachedSecond,
      immediate: immediateModule.foo,
    };

    URL.revokeObjectURL(url);
    URL.revokeObjectURL(otherUrl);
  })();
</script>`),
    { waitUntil: "load" },
  );

  await settled(page, () => (globalThis as { __blob?: unknown }).__blob !== undefined);

  const result = await page.evaluate(
    () =>
      (
        globalThis as {
          __blob?: {
            foo?: string;
            same?: boolean;
            different?: boolean;
            revokedError?: string;
            cachedSame?: boolean;
            immediate?: string;
          };
        }
      ).__blob,
  );
  expect(result).toEqual({
    foo: "bar",
    same: true,
    different: true,
    revokedError: "TypeError",
    cachedSame: true,
    immediate: "bar",
  });
}, 60_000);
