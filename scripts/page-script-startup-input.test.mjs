// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";
import ts from "typescript";

const compilerOptions = {
  module: ts.ModuleKind.CommonJS,
  target: ts.ScriptTarget.ES2022,
  esModuleInterop: true,
};
const compile = (source) => ts.transpileModule(source, { compilerOptions }).outputText;
const engineCode = compile(
  readFileSync(new URL("../packages/engine/src/eval/page-script.ts", import.meta.url), "utf8"),
);
const sourceScanCode = compile(
  readFileSync(new URL("../packages/page-script/src/source-scan.ts", import.meta.url), "utf8"),
);
const probeCode = compile(
  readFileSync(new URL("../packages/page-script/src/startup-probe.ts", import.meta.url), "utf8"),
);

function execute(code, imports = {}, globals = {}) {
  const exports = {};
  const require = (name) => {
    if (!Object.hasOwn(imports, name)) throw new Error(`Unexpected import: ${name}`);
    return imports[name];
  };
  runInNewContext(code, { exports, require, ...globals });
  return exports;
}

function dependency(values = {}) {
  return new Proxy(
    { __esModule: true, ...values },
    {
      get(target, key) {
        if (!Object.hasOwn(target, key))
          throw new Error(`Unexpected dependency use: ${String(key)}`);
        return target[key];
      },
    },
  );
}

const sourceScan = execute(sourceScanCode);
const cachedFonts = new Map();
let bufferCopies = [];
let uaFontProfile = null;
const engine = execute(
  engineCode,
  {
    "./page-isolate-entry.ts": dependency({ pageIsolateEntry: () => "page.js" }),
    "../../../core/pkg/kitesurf_core.glue.js": dependency({ default: "wasm glue" }),
    "../../../core/pkg/kitesurf_core_bg.wasm": dependency({ default: {} }),
    "@kitesurf/dom-shim": dependency({ DOM_SHIM_SOURCE: "dom shim" }),
    "@kitesurf/page-script": dependency({
      INTERNAL_STATE_SOURCE: "internal state",
      PAGE_SCRIPT_SOURCE: "page script",
    }),
    "@kitesurf/page-script/source-scan": dependency(sourceScan),
    "./page-script-rpc-session.ts": dependency(),
    "../tracing.ts": dependency(),
    "../tracing-local.ts": dependency({ localTraceParentProps: () => ({}) }),
    // The generator bounds runtime value JSON with the document cap.
    "../read-capped.ts": dependency({ MAX_DOCUMENT_BYTES: 16 * 1024 * 1024 }),
    "./attribution-tail.ts": dependency({ attributionTails: () => [] }),
    "./host-clock.ts": dependency({ makeWallClock: () => () => 0 }),
    "./walk-module-graph.ts": dependency({ FALLBACK_MODULE_RESOLVER_SOURCE: "resolver" }),
    "../cdp/font-profile.ts": dependency({ DEFAULT_FONT_PROFILE: "noto" }),
    "./page-isolate-host.ts": dependency({
      dropStashedPageModules: () => {},
      stashPageModules: () => "test-modules-id",
    }),
    "./outbound.ts": dependency({
      assetCacheRetainedBytes: () => cachedFonts.size,
      getCachedAssetByteLength: (path) => cachedFonts.get(path)?.byteLength,
      getCachedAssetBuffer: (path) => {
        bufferCopies.push(path);
        return cachedFonts.get(path);
      },
    }),
    "../wasm.ts": dependency({
      getUaFontProfile: () => uaFontProfile,
    }),
  },
  { crypto: { randomUUID: () => "test-uuid" }, URL },
);

// Captures the generated startup module by recording it in LOADER.load and throwing.
function captureLoadModules(startupInput) {
  const sentinel = new Error("captured LOADER.load");
  let modules;
  assert.throws(
    () =>
      engine.getOrCreatePageScript({
        env: {
          LOADER: {
            load: (options) => {
              modules = options.modules;
              throw sentinel;
            },
          },
        },
        ctx: { exports: { PageScriptTail: () => ({}) } },
        key: { connectionId: "connection", targetId: "target", navigateGeneration: 1 },
        pageOrigin: "https://example.test",
        startupInput,
        sandboxOutbound: { loaded: () => ({}) },
      }),
    (error) => error === sentinel,
  );
  assert.equal(typeof modules["__ks_startup_probe_input.js"], "string");
  return modules;
}

function startupModule(startupInput) {
  return captureLoadModules(startupInput)["__ks_startup_probe_input.js"];
}

function startupExports(source) {
  return execute(compile(source));
}

function startupSnapshot(input) {
  const probe = execute(probeCode, {
    "./__ks_startup_probe_input.js": input,
    "./wasm-glue.js": dependency({ initSync: () => {}, ks_bridge_install_desc_helpers: () => {} }),
    "./core_bg.wasm": dependency({ default: {} }),
    "./internals.ts": dependency({ ksInternals: {} }),
  });
  return probe.startupInputSnapshot;
}

test("startup metadata preserves HTML presence and UTF-16 length in the probe", () => {
  const cases = [
    { input: {}, hasHtml: false, htmlLength: 0 },
    { input: { html: null }, hasHtml: false, htmlLength: 0 },
    { input: { html: "" }, hasHtml: true, htmlLength: 0 },
    { input: { html: "hello" }, hasHtml: true, htmlLength: 5 },
    { input: { html: "a😀b" }, hasHtml: true, htmlLength: 4 },
    { input: { html: 123 }, hasHtml: false, htmlLength: 0 },
    { input: { html: false }, hasHtml: false, htmlLength: 0 },
    { input: { html: { length: 7 } }, hasHtml: false, htmlLength: 0 },
  ];

  for (const { input, hasHtml, htmlLength } of cases) {
    const generated = startupExports(startupModule(input));
    const snapshot = startupSnapshot(generated);

    assert.equal(snapshot.hasHtml, hasHtml);
    assert.equal(snapshot.htmlLength, htmlLength);
    assert.equal(generated.hasHtml, hasHtml);
    assert.equal(generated.htmlLength, htmlLength);
    assert.equal(Object.hasOwn(generated, "html"), false);
  }
});

test("startup module retains metadata instead of large HTML payloads", () => {
  const marker = "STARTUP_HTML_PAYLOAD_MARKER";
  const html = (length) => `<!--${marker}${"x".repeat(length - marker.length - 7)}-->`;
  const small = startupModule({ html: html(100000) });
  const large = startupModule({ html: html(900000) });

  assert.equal(small.length, large.length);

  for (const { source, length } of [
    { source: small, length: 100000 },
    { source: large, length: 900000 },
  ]) {
    assert.equal(source.includes(marker), false);

    const generated = startupExports(source);
    assert.equal(generated.hasHtml, true);
    assert.equal(generated.htmlLength, length);

    const snapshot = startupSnapshot(generated);
    assert.equal(snapshot.hasHtml, true);
    assert.equal(snapshot.htmlLength, length);
  }
});

test("other startup inputs survive generation and reach the probe", () => {
  const input = {
    html: "<p>page</p>",
    url: "https://example.test/path",
    cookies: "session=present",
    userAgent: "test agent",
    referrer: "https://example.test/previous",
    cdpDebug: true,
    fontProfile: "macos",
    scriptDescriptors: [
      { src: "/app.js", kind: "classic", body: "body", prefetchedSource: "source" },
    ],
  };
  const generated = startupExports(startupModule(input));

  assert.equal(generated.url, input.url);
  assert.equal(generated.cookies, input.cookies);
  assert.equal(generated.userAgent, input.userAgent);
  assert.equal(generated.referrer, input.referrer);
  assert.equal(generated.cdpDebug, true);
  assert.equal(generated.fontProfile, "macos");
  // The descriptors come from the generated module's realm, so compare them as plain JSON.
  assert.deepEqual(JSON.parse(JSON.stringify(generated.scriptDescriptors)), [
    { src: "/app.js", kind: "classic", bodyLength: 4, prefetchedLength: 6 },
  ]);

  const snapshot = startupSnapshot(generated);
  assert.equal(snapshot.url, input.url);
  assert.equal(snapshot.hasCookies, true);
  assert.equal(snapshot.scriptDescriptorCount, 1);
  assert.equal(snapshot.scriptDescriptorSample[0].bodyLen, 4);
  assert.equal(snapshot.scriptDescriptorSample[0].prefetchedLen, 6);
});

test("cached core shaping UA fonts are inlined as data modules when fontDefer is false", () => {
  const sansBuf = new Uint8Array([1, 2, 3]).buffer;
  const monoBuf = new Uint8Array([7, 8, 9]).buffer;
  const serifBuf = new Uint8Array([4, 5, 6]).buffer;
  uaFontProfile = {
    serifOnDemand: true,
    faces: ["/fonts/Sans.ttf", "", "", "", "/fonts/Serif.ttf", "", "", "", ""],
  };
  cachedFonts.set("/fonts/Sans.shaping.otf", sansBuf);
  cachedFonts.set("/fonts/NotoSansMono.shaping.otf", monoBuf);
  cachedFonts.set("/fonts/Serif.shaping.otf", serifBuf);
  try {
    // Pages without monospace markup omit the 102 KB mono shaping face.
    const plainModules = captureLoadModules({ fontDefer: false, html: "<p>hello</p>" });
    assert.equal(plainModules["__ks_font_0.bin"]?.data, sansBuf);
    assert.equal(plainModules["__ks_font_1.bin"], undefined);

    // Pages with monospace markup inline NotoSansMono.shaping.otf beside the core UA faces.
    const monoModules = captureLoadModules({ fontDefer: false, html: "<code>x</code>" });
    const source = monoModules["__ks_startup_probe_input.js"];
    assert.equal(monoModules["__ks_font_0.bin"]?.data, sansBuf);
    assert.equal(monoModules["__ks_font_1.bin"]?.data, monoBuf);
    assert.equal(monoModules["__ks_font_2.bin"], undefined);
    const exports = execute(compile(source), {
      "./__ks_font_0.bin": dependency({ default: sansBuf }),
      "./__ks_font_1.bin": dependency({ default: monoBuf }),
    });
    assert.equal(exports.inlinedFonts["/fonts/Sans.shaping.otf"], sansBuf);
    assert.equal(exports.inlinedFonts["/fonts/NotoSansMono.shaping.otf"], monoBuf);
    assert.equal(exports.inlinedFonts["/fonts/Serif.shaping.otf"], undefined);

    const evalInlined = (modules) => {
      const src = modules["__ks_startup_probe_input.js"];
      const imports = {};
      for (const [k, v] of Object.entries(modules)) {
        if (k.startsWith("__ks_font_")) imports[`./${k}`] = dependency({ default: v.data });
      }
      return execute(compile(src), imports).inlinedFonts;
    };

    // fontScan selects full faces for outline-demanded groups and shaping faces for the rest.
    const sansFull = new Uint8Array([10, 11]).buffer;
    const symFull = new Uint8Array([12, 13]).buffer;
    const symShaping = new Uint8Array([16, 17]).buffer;
    const cjkShaping = new Uint8Array([14, 15]).buffer;
    const cjkFull = new Uint8Array([18, 19]).buffer;
    cachedFonts.set("/fonts/Sans.ttf", sansFull);
    cachedFonts.set("/fonts/NotoSansSymbols.ttf", symFull);
    cachedFonts.set("/fonts/NotoSansSymbols.shaping.otf", symShaping);
    cachedFonts.set("/fonts/NotoSansCJKsc-Regular.shaping.otf", cjkShaping);
    cachedFonts.set("/fonts/NotoSansCJKsc-Regular.woff2", cjkFull);
    const scopedHtml = "<p>漢字</p><svg><text>✓</text></svg>";
    const scopedScan = sourceScan.scanSourceFonts(scopedHtml);
    const scopedInlined = evalInlined(
      captureLoadModules({ fontDefer: false, html: scopedHtml, fontScan: scopedScan }),
    );
    assert.equal(scopedInlined["/fonts/Sans.ttf"], sansFull);
    assert.equal(scopedInlined["/fonts/NotoSansSymbols.ttf"], symFull);
    assert.equal(scopedInlined["/fonts/NotoSansCJKsc-Regular.shaping.otf"], cjkShaping);
    assert.equal(scopedInlined["/fonts/Serif.ttf"], undefined);
    assert.equal(scopedInlined["/fonts/Serif.shaping.otf"], undefined);

    // pixelFree sessions always load shaping faces even when SVG contains non-Latin glyphs.
    const pixelFreeInlined = evalInlined(
      captureLoadModules({
        fontDefer: false,
        pixelFree: true,
        html: scopedHtml,
        fontScan: scopedScan,
      }),
    );
    assert.equal(pixelFreeInlined["/fonts/Sans.shaping.otf"], sansBuf);
    assert.equal(pixelFreeInlined["/fonts/NotoSansSymbols.shaping.otf"], symShaping);
    assert.equal(pixelFreeInlined["/fonts/NotoSansCJKsc-Regular.shaping.otf"], cjkShaping);
    assert.equal(pixelFreeInlined["/fonts/Sans.ttf"], undefined);
    assert.equal(pixelFreeInlined["/fonts/NotoSansSymbols.ttf"], undefined);

    // Full-outline mode (<canvas>) includes full CJK when cached and within the 6 MiB budget.
    const canvasHtml = "<canvas width=10 height=10></canvas><p>漢字</p>";
    const canvasInlined = evalInlined(
      captureLoadModules({
        fontDefer: false,
        html: canvasHtml,
        fontScan: sourceScan.scanSourceFonts(canvasHtml),
      }),
    );
    assert.equal(canvasInlined["/fonts/Sans.ttf"], sansFull);
    assert.equal(canvasInlined["/fonts/NotoSansCJKsc-Regular.woff2"], cjkFull);
    assert.equal(canvasInlined["/fonts/NotoSansCJKsc-Regular.shaping.otf"], undefined);

    // 6 MiB cap selects smaller faces first and avoids copying rejected over-budget buffers.
    cachedFonts.clear();
    const bigBuf = new Uint8Array(4 * 1024 * 1024).buffer;
    const medBuf = new Uint8Array(3 * 1024 * 1024).buffer;
    const smallBuf = new Uint8Array(1024).buffer;
    cachedFonts.set("/fonts/Sans.ttf", bigBuf);
    cachedFonts.set("/fonts/NotoSansSymbols.ttf", medBuf);
    cachedFonts.set("/fonts/NotoSansCJKsc-Regular.shaping.otf", smallBuf);
    bufferCopies = [];
    const cappedInlined = evalInlined(
      captureLoadModules({ fontDefer: false, html: scopedHtml, fontScan: scopedScan }),
    );
    assert.equal(cappedInlined["/fonts/NotoSansCJKsc-Regular.shaping.otf"], smallBuf);
    assert.equal(cappedInlined["/fonts/NotoSansSymbols.ttf"], medBuf);
    assert.equal(cappedInlined["/fonts/Sans.ttf"], undefined);
    assert.equal(bufferCopies.includes("/fonts/Sans.ttf"), false);
  } finally {
    cachedFonts.clear();
    bufferCopies = [];
    uaFontProfile = null;
  }
});
