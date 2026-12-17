// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";
import { waitForTitle } from "./waits";

test("a blob worker answers messages and sees a worker global", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const reply = await page.evaluate(async () => {
    const source = `
      var seen = 0;
      self.onmessage = function (e) {
        seen += 1;
        postMessage({
          echo: e.data,
          seen: seen,
          name: self.name,
          isScope: self instanceof DedicatedWorkerGlobalScope,
          noDocument: typeof document === "undefined",
          protocol: location.protocol,
          ua: navigator.userAgent.length > 0,
          // MapLibre's worker serializer tests instanceof ImageData unguarded.
          imageData: new ImageData(2, 1).data.length,
          emptyImageData: (function () {
            try {
              new ImageData(new Uint8ClampedArray(0), 1);
              return "no error";
            } catch (err) {
              return err.name;
            }
          })(),
        });
      };`;
    const url = URL.createObjectURL(new Blob([source], { type: "text/javascript" }));
    const worker = new Worker(url, { name: "echo" });
    const replies: unknown[] = [];
    await new Promise<void>((resolve) => {
      worker.onmessage = (e) => {
        replies.push(e.data);
        if (replies.length === 2) resolve();
      };
      worker.postMessage({ n: 1 });
      worker.postMessage({ n: 2, nested: [1, { deep: true }] });
    });
    worker.terminate();
    return replies;
  });
  expect(reply).toEqual([
    {
      echo: { n: 1 },
      seen: 1,
      name: "echo",
      isScope: true,
      noDocument: true,
      protocol: "blob:",
      ua: true,
      imageData: 8,
      emptyImageData: "InvalidStateError",
    },
    {
      echo: { n: 2, nested: [1, { deep: true }] },
      seen: 2,
      name: "echo",
      isScope: true,
      noDocument: true,
      protocol: "blob:",
      ua: true,
      imageData: 8,
      emptyImageData: "InvalidStateError",
    },
  ]);
});

test("a data: worker runs, and a relative importScripts URL is invalid there", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const reply = await page.evaluate(async () => {
    const source =
      "var r = 6 * 7; try { importScripts('x.js'); } catch (e) { r = [r, e.name]; } postMessage(r);";
    const worker = new Worker("data:text/javascript," + encodeURIComponent(source));
    const data = await new Promise((resolve) => {
      worker.addEventListener("message", (e) => resolve(e.data), { once: true });
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual([42, "SyntaxError"]);
});

test("importScripts runs prefetched scripts in order, each time it is called", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const reply = await page.evaluate(async () => {
    const blobUrl = (text: string) => URL.createObjectURL(new Blob([text]));
    const a = blobUrl("var log = (self.log || []).concat('a'); function fromA() { return 'A'; }");
    const b = blobUrl("log.push('b');");
    const broken = blobUrl("var = ;");
    const unnamed = blobUrl("log.push('unnamed');");
    // nested calls late(), which its importer declares after the importScripts call.
    const nested = blobUrl("self.fromNested = late();");
    const importer = blobUrl(
      `importScripts(${JSON.stringify(nested)}); function late() { return 'L'; }`,
    );
    const revoked = blobUrl("log.push('revoked');");
    URL.revokeObjectURL(revoked);
    const source = `
      importScripts(${JSON.stringify(a)}, ${JSON.stringify(b)});
      importScripts(${JSON.stringify(a)});
      var errors = [];
      try { importScripts(${JSON.stringify(broken)}); } catch (e) { errors.push(e.name); }
      // A computed URL is never prefetched, so it fails like a script that did not load.
      try { importScripts(${JSON.stringify(unnamed)} + ""); } catch (e) { errors.push(e.name); }
      try { importScripts("http://[bad"); } catch (e) { errors.push(e.name); }
      // A blob: URL cannot be a base, so a relative URL does not parse.
      try { importScripts("lib.js"); } catch (e) { errors.push(e.name); }
      // b runs before the script that failed to load stops the call.
      try { importScripts(${JSON.stringify(b)}, ${JSON.stringify(revoked)}); } catch (e) { errors.push(e.name); }
      importScripts(${JSON.stringify(importer)});
      postMessage({ log: log, fromA: fromA(), fromNested: self.fromNested, errors: errors });`;
    const worker = new Worker(blobUrl(source));
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual({
    log: ["a", "b", "a", "b"],
    fromA: "A",
    fromNested: "L",
    errors: ["SyntaxError", "NetworkError", "SyntaxError", "SyntaxError", "NetworkError"],
  });
});

test("only real importScripts calls are prefetched, and a deep script leaves the page", async ({
  page,
}) => {
  await setContent(page, "<p id=x>alive</p>");
  const reply = await page.evaluate(async () => {
    const blobUrl = (text: string) => URL.createObjectURL(new Blob([text]));
    const run = (source: string) =>
      new Promise((resolve) => {
        const worker = new Worker(blobUrl(source));
        worker.onmessage = (e) => {
          worker.terminate();
          resolve(e.data);
        };
        worker.onerror = (e) => {
          worker.terminate();
          resolve(`error: ${e.message}`);
        };
      });
    // A computed call loads only a script the scan prefetched, which shows what the scan found.
    const urls = ["comment", "string", "regex"].map((name) => blobUrl(`log.push('${name}');`));
    const mentions = `
      // importScripts(${JSON.stringify(urls[0])})
      var s = 'importScripts(${JSON.stringify(urls[1])})';
      var re = /importScripts(${JSON.stringify(urls[2]).replace(/\//g, "\\/")})/;
      var log = [];
      var urls = ${JSON.stringify(urls)};
      for (var i = 0; i < urls.length; i++) {
        try { importScripts(urls[i] + ""); } catch (e) { log.push(e.name); }
      }
      postMessage(log);`;
    const lib = blobUrl("self.lib = 1;");
    // Smaller parser frames let Boa prefetch at 500 levels. Stay beyond its stack budget
    // while keeping the source valid for V8, which executes it in the worker.
    const depth = 900;
    const deep = `
      var nested = ${"(".repeat(depth)}1${")".repeat(depth)};
      try { importScripts(${JSON.stringify(lib)}); postMessage([nested, self.lib]); }
      catch (e) { postMessage([nested, e.name]); }`;
    return { mentions: await run(mentions), deep: await run(deep) };
  });
  expect(reply).toEqual({
    mentions: ["NetworkError", "NetworkError", "NetworkError"],
    deep: [1, "NetworkError"],
  });
  expect(await page.evaluate(() => document.getElementById("x")?.textContent)).toBe("alive");
});

test("importScripts loads a cross-origin script no-cors and mutes its errors", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const reply = await page.evaluate(async () => {
    const base = "https://ks-alt.invalid/__fixtures/worker-import-nocors/";
    const source = `
      var reply = {};
      importScripts(${JSON.stringify(base + "lib.js")});
      reply.lib = self.noCors;
      try { importScripts(${JSON.stringify(base + "broken.js")}); } catch (e) { reply.broken = e.name; }
      postMessage(reply);`;
    const worker = new Worker(URL.createObjectURL(new Blob([source])));
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual({ lib: "lib", broken: "NetworkError" });
});

test("a redirected worker imports relative to its final URL", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const reply = await page.evaluate(async () => {
    const worker = new Worker(
      "/__fixtures/cors-redirect?to=" +
        encodeURIComponent("/__fixtures/worker-imports-dir/main.js"),
    );
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
      worker.onerror = () => resolve("error");
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual("dir");
});

test("an http worker imports scripts relative to its own URL", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const reply = await page.evaluate(async () => {
    const worker = new Worker("/__fixtures/worker-imports.js");
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual({ lib: 42, nested: "boolean", order: ["lib", "nested"] });
});

test("an http worker loads from the page origin and fetches through the gateway", async ({
  page,
}) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const reply = await page.evaluate(async () => {
    const worker = new Worker("/__fixtures/worker-echo.js");
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
      worker.postMessage("ping");
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual({
    echo: "ping",
    hops: 1,
    href: "http://127.0.0.1:8787/__fixtures/worker-echo.js",
    body: "kitesurf-xhr-ok",
  });
});

test("a worker's same-origin fetch stays same-origin across a redirect", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const reply = await page.evaluate(async () => {
    // The redirect answers without CORS headers, so only a same-origin hop can follow it.
    const urls = ["/__fixtures/response-shapes/page.html", "/__fixtures/response-shapes/redirect"];
    const source =
      "const go = (u) => fetch(u).then((r) => r.status + ' ' + r.type, () => 'rejected');" +
      `Promise.all(${JSON.stringify(urls.map((u) => location.origin + u))}.map(go))` +
      ".then((r) => postMessage(r));";
    const worker = new Worker(URL.createObjectURL(new Blob([source])));
    const data = await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
    });
    worker.terminate();
    return data;
  });
  expect(reply).toEqual(["200 basic", "200 basic"]);
});

// A worker runs with its creator's origin, so a cross-origin hop of its script fetch would supply
// source the engine still treats as the creator's own.
const WORKER_REDIRECT_PAGE = "http://127.0.0.1:8787/__fixtures/worker-host.html";
const WORKER_ORIGIN = "http://127.0.0.1:8787";
const FOREIGN_WORKER_ORIGIN = "https://ks-alt.invalid";

const workerRedirectCases = [
  {
    name: "a same-origin worker script redirect still loads",
    to: WORKER_ORIGIN,
    allowed: true,
  },
  {
    name: "a cross-origin worker script redirect is refused before the hop",
    to: FOREIGN_WORKER_ORIGIN,
    allowed: false,
  },
  {
    name: "a redirect that leaves the creator origin is refused before the foreign hop",
    to: WORKER_ORIGIN,
    via: FOREIGN_WORKER_ORIGIN,
    allowed: false,
  },
  {
    // A page that replaces URL's origin getter gets past an in-page origin check, so the
    // redirect check must not read the page's URL.
    name: "a page-replaced URL origin cannot widen a worker script redirect",
    to: FOREIGN_WORKER_ORIGIN,
    poison: true,
    allowed: false,
  },
];

for (const testCase of workerRedirectCases) {
  test(testCase.name, async ({ page }) => {
    await page.goto(WORKER_REDIRECT_PAGE, { waitUntil: "domcontentloaded" });
    const key = Math.random().toString(36).slice(2);
    const terminal = `${testCase.to}/__fixtures/worker-hop/${key}.js`;
    const target = testCase.via
      ? `${testCase.via}/__fixtures/worker-hop-back?key=${key}&to=${encodeURIComponent(terminal)}`
      : terminal;
    const start = "/__fixtures/cors-redirect?to=" + encodeURIComponent(target);
    const poison = testCase.poison
      ? `var pageOrigin = new NativeURL(location.href).origin;
         var descriptor = Object.getOwnPropertyDescriptor(NativeURL.prototype, "origin");
         Object.defineProperty(NativeURL.prototype, "origin", {
           configurable: true,
           get: function () { return pageOrigin; },
         });
         var restore = function () {
           Object.defineProperty(NativeURL.prototype, "origin", descriptor);
         };`
      : "var restore = function () {};";
    const outcome = (await page.evaluate(`
      new Promise(function (resolve) {
        var NativeURL = URL;
        ${poison}
        var w = new Worker(${JSON.stringify(start)});
        w.onmessage = function (e) { restore(); resolve({ message: e.data }); };
        w.onerror = function () { restore(); resolve({ error: true }); };
      })
    `)) as { message?: string; error?: boolean };
    const hits = (await page.evaluate(
      `Promise.all([${JSON.stringify(`/__fixtures/worker-hop-hits/${key}`)},
        ${JSON.stringify(`/__fixtures/worker-hop-hits/back-${key}`)}]
        .map((u) => fetch(u).then((r) => r.json()).then((b) => b.hits)))`,
    )) as number[];
    expect(hits, "requests the redirect target and the foreign hop received").toEqual([
      testCase.allowed ? 1 : 0,
      0,
    ]);
    expect(outcome).toEqual(testCase.allowed ? { message: `hop:${key}` } : { error: true });
  });
}

test("transferred buffers detach on the sender and arrive intact", async ({ page }) => {
  await setContent(
    page,
    `<script>
      globalThis.runTransfer = async function () {
        var source = "self.onmessage = function (e) {" +
          "var bytes = new Uint8Array(e.data); var sum = 0;" +
          "for (var i = 0; i < bytes.length; i++) sum += bytes[i];" +
          "var back = new Uint8Array([sum & 255]).buffer;" +
          "postMessage({ sum: sum, length: bytes.length, back: back }, [back]); };";
        var worker = new Worker(URL.createObjectURL(new Blob([source])));
        var buffer = new Uint8Array([1, 2, 3, 4]).buffer;
        var reply = await new Promise(function (resolve) {
          worker.onmessage = function (e) { resolve(e.data); };
          worker.postMessage(buffer, [buffer]);
        });
        worker.terminate();
        var portThrew = "";
        try {
          var port = new MessageChannel().port1;
          new Worker(URL.createObjectURL(new Blob([""]))).postMessage(port, [port]);
        } catch (err) {
          portThrew = err.name;
        }
        return JSON.stringify({
          detached: buffer.byteLength,
          sum: reply.sum,
          length: reply.length,
          back: Array.from(new Uint8Array(reply.back)),
          backIsBuffer: reply.back instanceof ArrayBuffer,
          portThrew: portThrew,
        });
      };
    </script>`,
  );
  const out = await page.evaluate(async () => {
    const run = Reflect.get(globalThis, "runTransfer") as () => Promise<string>;
    return JSON.parse(await run());
  });
  expect(out).toEqual({
    detached: 0,
    sum: 10,
    length: 4,
    back: [10],
    backIsBuffer: true,
    portThrew: "DataCloneError",
  });
});

test("terminate and self.close free the slot for the next worker", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const out = await page.evaluate(async () => {
    const blob = (src: string) => URL.createObjectURL(new Blob([src]));
    const firstReply = (w: Worker) =>
      new Promise((resolve) => {
        w.onmessage = (e) => resolve(e.data);
        w.onerror = () => resolve("error");
      });
    const a = new Worker(blob("postMessage('a')"));
    const aSaid = await firstReply(a);
    a.terminate();
    const b = new Worker(blob("postMessage('b')"));
    const bSaid = await firstReply(b);
    b.terminate();
    const c = new Worker(
      blob(
        "postMessage('c'); close(); postMessage('same task'); setTimeout(function () { postMessage('later task'); }, 0)",
      ),
    );
    const cSaid: unknown[] = [];
    await new Promise<void>((resolve) => {
      c.onmessage = (e) => cSaid.push(e.data);
      setTimeout(resolve, 500);
    });
    const d = new Worker(blob("postMessage('d')"));
    const dSaid = await firstReply(d);
    d.terminate();
    return { aSaid, bSaid, cSaid, dSaid };
  });
  expect(out).toEqual({ aSaid: "a", bSaid: "b", cSaid: ["c", "same task"], dSaid: "d" });
});

test("uncaught worker errors fire error on the Worker unless the worker handles them", async ({
  page,
}) => {
  await setContent(page, "<p>x</p>");
  const out = await page.evaluate(async () => {
    const run = (src: string, message: unknown) =>
      new Promise<unknown>((resolve) => {
        const w = new Worker(URL.createObjectURL(new Blob([src])));
        w.onerror = (e) => {
          e.preventDefault();
          resolve({ error: e.message, line: e.lineno, file: e.filename.slice(0, 5) });
          w.terminate();
        };
        w.onmessage = (e) => {
          resolve({ message: e.data });
          w.terminate();
        };
        w.postMessage(message);
      });
    const thrown = await run("self.onmessage = function () {\n  throw new Error('boom');\n};", 1);
    const handled = await run(
      "self.onerror = function () { postMessage('handled'); return true; };\n" +
        "self.onmessage = function () { throw new Error('quiet'); };",
      1,
    );
    return { thrown, handled };
  });
  expect(out).toEqual({
    thrown: { error: "Uncaught Error: boom", line: 2, file: "blob:" },
    handled: { message: "handled" },
  });
});

const firstReport = `
  globalThis.firstReport = function (src) {
    return new Promise(function (resolve) {
      var w = new Worker(URL.createObjectURL(new Blob([src])));
      w.onerror = function (e) { resolve({ error: e.constructor.name }); w.terminate(); };
      w.onmessage = function (e) {
        resolve({ message: e.data === undefined ? "undefined" : e.data });
        w.terminate();
      };
    });
  };`;

test("a worker script that does not parse fires a plain Event", async ({ page }) => {
  await setContent(page, `<script>${firstReport}</script>`);
  const out = await page.evaluate(() =>
    (Reflect.get(globalThis, "firstReport") as (s: string) => Promise<unknown>)("postMessage(1;"),
  );
  expect(out).toEqual({ error: "Event" });
});

test("a posted undefined arrives as undefined, and a null transfer throws TypeError", async ({
  page,
}) => {
  await setContent(page, `<script>${firstReport}</script>`);
  const out = await page.evaluate(async () => {
    const run = Reflect.get(globalThis, "firstReport") as (s: string) => Promise<unknown>;
    return {
      undef: await run("postMessage(undefined)"),
      nullTransfer: await run(
        "try { postMessage(false, [null]); } catch (e) { postMessage(e.constructor.name); }",
      ),
    };
  });
  expect(out).toEqual({ undef: { message: "undefined" }, nullTransfer: { message: "TypeError" } });
});

test("posting a SharedArrayBuffer throws DataCloneError on both sides", async ({ page }) => {
  await setContent(
    page,
    `<script>${firstReport}
      globalThis.runShared = async function () {
        var fromPage = "posted";
        var w = new Worker(URL.createObjectURL(new Blob([""])));
        try { w.postMessage({ nested: [new Uint8Array(new SharedArrayBuffer(4))] }); }
        catch (e) { fromPage = e.name; }
        w.terminate();
        var fromWorker = await firstReport(
          "try { postMessage(new SharedArrayBuffer(4)); } catch (e) { postMessage(e.name); }",
        );
        return JSON.stringify({ fromPage: fromPage, fromWorker: fromWorker });
      };
    </script>`,
  );
  const out = await page.evaluate(async () =>
    JSON.parse(await (Reflect.get(globalThis, "runShared") as () => Promise<string>)()),
  );
  expect(out).toEqual({ fromPage: "DataCloneError", fromWorker: { message: "DataCloneError" } });
});

test("a worker's clock starts at its creation", async ({ page }) => {
  await setContent(page, `<script>${firstReport}</script>`);
  const out = await page.evaluate(async () => {
    const run = Reflect.get(globalThis, "firstReport") as (s: string) => Promise<unknown>;
    const reply = (await run(
      "postMessage([performance.now(), performance.timeOrigin + performance.now()])",
    )) as { message: [number, number] };
    const [workerNow, workerEpoch] = reply.message;
    return {
      nowCountsFromWorkerStart: workerNow > 0 && workerNow < 60_000,
      epochMatchesPage: Math.abs(performance.timeOrigin + performance.now() - workerEpoch) < 60_000,
    };
  });
  expect(out).toEqual({ nowCountsFromWorkerStart: true, epochMatchesPage: true });
});

test("cross-origin and module workers throw at construction", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const names = await page.evaluate(() => {
    const nameOf = (fn: () => unknown) => {
      try {
        fn();
        return "constructed";
      } catch (err) {
        return String(Reflect.get(Object(err), "name"));
      }
    };
    return {
      crossOrigin: nameOf(() => new Worker("https://example.com/w.js")),
      module: nameOf(() => new Worker("/__fixtures/worker-echo.js", { type: "module" })),
      shared: nameOf(() => new SharedWorker("/__fixtures/worker-echo.js")),
      noArguments: nameOf(() => Reflect.construct(Worker, [])),
    };
  });
  expect(names).toEqual({
    crossOrigin: "SecurityError",
    module: "NotSupportedError",
    shared: "SecurityError",
    noArguments: "TypeError",
  });
});

test("the page's CSP gates blob: and data: workers", async ({ page }) => {
  await setContent(
    page,
    `<meta http-equiv="Content-Security-Policy" content="script-src 'unsafe-inline' blob:">`,
  );
  const out = await page.evaluate(async () => {
    const firstReply = (url: string) =>
      new Promise((resolve) => {
        const w = new Worker(url);
        w.onmessage = (e) => {
          resolve(e.data);
          w.terminate();
        };
        w.onerror = () => resolve("error");
      });
    return {
      blob: await firstReply(URL.createObjectURL(new Blob(["postMessage('up')"]))),
      data: await firstReply("data:text/javascript,postMessage('up')"),
    };
  });
  expect(out).toEqual({ blob: "up", data: "error" });
});

test("Clerk's timer worker ticks", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const ticks = await page.evaluate(async () => {
    const source = `
      var timers = {};
      self.addEventListener("message", function (e) {
        if (e.data.type === "setTimeout") {
          timers[e.data.id] = setTimeout(function () {
            self.postMessage({ id: e.data.id });
          }, e.data.ms);
        }
      });`;
    const worker = new Worker(URL.createObjectURL(new Blob([source])));
    const fired: number[] = [];
    await new Promise<void>((resolve) => {
      worker.addEventListener("message", (e) => {
        fired.push(e.data.id);
        if (fired.length === 2) resolve();
      });
      worker.postMessage({ type: "setTimeout", id: 2, ms: 60 });
      worker.postMessage({ type: "setTimeout", id: 1, ms: 10 });
    });
    worker.terminate();
    return fired;
  });
  expect(ticks).toEqual([1, 2]);
});

test("navigating away terminates the old document's workers", async ({ page }) => {
  const startWorker = () =>
    page.evaluate(async () => {
      const worker = new Worker(URL.createObjectURL(new Blob(["postMessage('up')"])));
      return await new Promise((resolve) => {
        worker.onmessage = (e) => resolve(e.data);
        worker.onerror = () => resolve("error");
      });
    });
  await setContent(page, "<p>first</p>");
  expect(await startWorker()).toBe("up");
  await setContent(page, "<p>second</p>");
  expect(await startWorker()).toBe("up");
});

test("a worker started during load reaches its page", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-at-load.html", {
    waitUntil: "domcontentloaded",
  });
  const title = await waitForTitle(page, "WORKER:", { prefix: true, timeout: 20_000 });
  expect(JSON.parse(title.slice("WORKER:".length))).toEqual({
    origin: "http://127.0.0.1:8787",
    body: "kitesurf-xhr-ok",
  });
});

test("setDocumentContent frees the slot for the new document's workers", async ({
  page,
  cdpSession,
}) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/worker-host.html", {
    waitUntil: "domcontentloaded",
  });
  const first = await page.evaluate(async () => {
    const worker = new Worker(URL.createObjectURL(new Blob(["postMessage('up')"])));
    return await new Promise((resolve) => {
      worker.onmessage = (e) => resolve(e.data);
    });
  });
  expect(first).toBe("up");
  const { frameTree } = await cdpSession.send("Page.getFrameTree");
  await cdpSession.send("Page.setDocumentContent", {
    frameId: frameTree.frame.id,
    html:
      "<script>var w = new Worker(URL.createObjectURL(new Blob(['postMessage(\"second\")'])));" +
      "w.onmessage = function (e) { document.title = 'DOC:' + e.data; };" +
      "w.onerror = function () { document.title = 'DOC:error'; };</script>",
  });
  expect(await waitForTitle(page, "DOC:", { prefix: true, timeout: 20_000 })).toBe("DOC:second");
});

test("a worker created in an OOPIF reports to that frame", async ({ page }) => {
  await page.goto("http://localhost:8787/__fixtures/oopif-host-worker.html", {
    waitUntil: "load",
    timeout: 60_000,
  });
  const title = await waitForTitle(page, "OOPIF-WORKER:", { prefix: true, timeout: 30_000 });
  expect(JSON.parse(title.slice("OOPIF-WORKER:".length))).toEqual({
    worker: "error",
    message: "Failed to start worker: no isolate slot is free for this worker",
  });
});

test("workers past the budget wait for a slot and then run", async ({ page }) => {
  await setContent(page, "<p>x</p>");
  const result = await page.evaluate(async () => {
    // Keep each worker alive via `onmessage` until explicitly terminated so the
    // budget saturates and exercises the FIFO queue.
    const source = "onmessage = () => {}; postMessage('up')";
    const url = "data:text/javascript," + encodeURIComponent(source);
    const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
    const workers: Worker[] = [];
    const replied = new Set<number>();
    const errored = new Set<number>();
    for (let index = 0; index < 4; index++) {
      const worker = new Worker(url);
      worker.onmessage = () => replied.add(index);
      worker.onerror = () => errored.add(index);
      workers.push(worker);
    }
    await wait(800);
    const startedAtOnce = replied.size;
    // Free a slot whenever a worker has answered, so the queued starts run.
    for (let round = 0; round < 10 && replied.size < workers.length; round++) {
      for (const [index, worker] of workers.entries()) {
        if (replied.has(index)) worker.terminate();
      }
      await wait(600);
    }
    const total = replied.size;
    for (const worker of workers) worker.terminate();
    return { startedAtOnce, total, errored: errored.size };
  });
  // The platform allows four dynamic workers, so the reserves leave fewer than
  // four for the page: the extras wait instead of failing.
  expect(result.errored).toBe(0);
  expect(result.startedAtOnce).toBeGreaterThan(0);
  expect(result.startedAtOnce).toBeLessThan(4);
  expect(result.total).toBe(4);
}, 120_000);

test("a queued worker receives buffered postMessage once a slot frees and times out if blocked", async ({
  page,
}) => {
  await setContent(page, "<p>x</p>");
  const result = await page.evaluate(async () => {
    const aliveUrl =
      "data:text/javascript," + encodeURIComponent("onmessage = () => {}; postMessage('up')");
    const echoUrl =
      "data:text/javascript," +
      encodeURIComponent("onmessage = (e) => postMessage('echo:' + e.data);");
    const a = new Worker(aliveUrl);
    await new Promise<void>((resolve) => {
      a.onmessage = () => resolve();
    });
    const queued = new Worker(echoUrl);
    const echoed = new Promise<string>((resolve) => {
      queued.onmessage = (e) => resolve(String(e.data));
    });
    queued.postMessage("ping");
    a.terminate();
    const gotEcho = await echoed;

    // Now keep `queued` alive and ensure a new worker past the deadline errors cleanly.
    const blocked = new Worker(aliveUrl);
    const blockedErr = await new Promise<string>((resolve) => {
      blocked.onerror = (e) => resolve(e.message || "error");
      blocked.onmessage = () => resolve("started");
    });
    queued.terminate();
    blocked.terminate();
    return { gotEcho, blockedErr };
  });
  expect(result.gotEcho).toBe("echo:ping");
  expect(result.blockedErr).toContain("no isolate slot is free");
}, 60_000);

test("idle reclaim waits until a worker finishes reading a fetch body", async ({ page }) => {
  await page.goto("http://127.0.0.1:8787/__fixtures/policy-doc.html", {
    waitUntil: "domcontentloaded",
    timeout: 30_000,
  });
  const results = await page.evaluate(async () => {
    const runWorker = (code: string) =>
      new Promise<number>((resolve, reject) => {
        const url = URL.createObjectURL(new Blob([code], { type: "text/javascript" }));
        const w = new Worker(url);
        w.onmessage = (e) => resolve(Number(e.data));
        w.onerror = (e) => reject(new Error(e.message));
        setTimeout(
          () => reject(new Error("worker closed before posting fetch body length")),
          10_000,
        );
      });
    const arrayBufferLen = await runWorker(
      `fetch('/__fixtures/slow-red.png?ms=400').then(r => r.arrayBuffer()).then(b => postMessage(b.byteLength));`,
    );
    const pipeLen = await runWorker(
      `fetch('/__fixtures/slow-red.png?ms=400').then(r => { let n = 0; return r.body.pipeTo(new WritableStream({ write(c) { n += c.byteLength; } })).then(() => postMessage(n)); });`,
    );
    return { arrayBufferLen, pipeLen };
  });
  expect(results.arrayBufferLen).toBeGreaterThan(0);
  expect(results.pipeLen).toBe(results.arrayBufferLen);
}, 60_000);
