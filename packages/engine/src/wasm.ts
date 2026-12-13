// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Initializes core WebAssembly on demand and exposes document, render, and font helpers.

import wasmModule from "../../core/pkg/kitesurf_core_bg.wasm";
import type { ParsedStyleSheet } from "@kitesurf/jsrpc-types/query-dom";
import type { NavigateSourceScan } from "@kitesurf/page-script/source-scan";
import { registerEngineWasmProbe } from "./engine-wasm-probe.ts";
import { setDomFactory } from "./cdp/dom-release.ts";
import { setTextCodec } from "./text-store.ts";
import { forEachUtf8ByteChunk, forEachUtf8Chunk } from "./utf8-chunks.ts";
import {
  initSync,
  DomHandle,
  DocScanner,
  ZlibTextEncoder,
  ZlibTextDecoder,
  ks_parse_stylesheet_structured,
  ks_render_html_to_image,
  stripFontForShaping as ks_strip_font_for_shaping,
  uaFontProfile as ks_ua_font_profile,
  __setBridgeFetchResource,
} from "kitesurf-core";

let coreWasmMemory: WebAssembly.Memory | null = null;
let coreWasmInitialBytes = 0;

export function getEngineWasmBytes(): number {
  return coreWasmMemory ? coreWasmMemory.buffer.byteLength : 0;
}

export function getEngineWasmInitialBytes(): number {
  return coreWasmInitialBytes;
}

let initialized = false;
// Delay initSync until a parent DOM or render operation needs the core instance.
function ensureInit(): void {
  if (initialized) return;
  __setBridgeFetchResource((_id: number, _url: string, _kind: string) => {});
  // Parent instances need no-op imports when the wasm is instrumented for memprof.
  const noopMemprofImports = new Proxy<WebAssembly.ModuleImports>({}, { get: () => () => {} });
  // Capture exported memory while initSync creates its otherwise-hidden instance.
  const OrigInstance = WebAssembly.Instance;
  // SAFETY: This view narrows the temporary mutation to WebAssembly.Instance only.
  // The platform declaration does not provide a mutable namespace-slot type.
  // Verified by: packages/engine/test/e2e/target-dom-reclaim.e2e.test.ts.
  const wasmNs = WebAssembly as { Instance: typeof WebAssembly.Instance };
  const instrumentedInstance = function Instance(
    module: WebAssembly.Module,
    imports?: WebAssembly.Imports,
  ) {
    if (imports && !imports.wmprof) {
      imports.wmprof = noopMemprofImports;
    }
    const inst = new OrigInstance(module, imports);
    if (inst.exports && inst.exports.memory instanceof WebAssembly.Memory) {
      coreWasmMemory = inst.exports.memory;
    }
    return inst;
  };
  Object.defineProperty(instrumentedInstance, "prototype", { value: OrigInstance.prototype });
  // SAFETY: The wrapper returns a native instance and preserves its prototype.
  // TypeScript cannot infer a constructor signature from this function expression.
  // Verified by: packages/engine/test/e2e/target-dom-reclaim.e2e.test.ts.
  // eslint-disable-next-line kitesurf/no-chained-type-assertions -- Dynamic wasm constructor bridge.
  wasmNs.Instance = instrumentedInstance as unknown as typeof WebAssembly.Instance;
  try {
    initSync({ module: wasmModule });
  } finally {
    wasmNs.Instance = OrigInstance;
  }
  coreWasmInitialBytes = getEngineWasmBytes();
  registerEngineWasmProbe({
    bytes: getEngineWasmBytes,
    initialBytes: getEngineWasmInitialBytes,
  });
  initialized = true;
}

// `scripting` is on for a document whose scripts run, so its <noscript> stays inert; it is off
// for frames whose scripts were stripped, which keep their fallback content.
export function createDom(html: string, baseUrl: string, scripting: boolean): DomHandle {
  ensureInit();
  return scripting ? DomHandle.scripted(html, baseUrl) : new DomHandle(html, baseUrl);
}

setDomFactory((html, baseUrl) => createDom(html, baseUrl, true));

const ZLIB_ENCODE_CHUNK_UNITS = 32 * 1024;
const ZLIB_DECODE_CHUNK_BYTES = 64 * 1024;

// Compress only once core wasm is already initialized so retention never forces eager initSync.
let zlibUtf8Decoder: TextDecoder | null = null;

setTextCodec({
  compress(text: string): Uint8Array | null {
    if (!initialized) return null;
    const encoder = new ZlibTextEncoder();
    try {
      forEachUtf8Chunk(text, ZLIB_ENCODE_CHUNK_UNITS, (chunk) => {
        encoder.push(chunk);
      });
      return encoder.finish();
    } finally {
      encoder.free();
    }
  },
  decompress(bytes: Uint8Array, maxUtf8Bytes: number): string {
    ensureInit();
    const decoder = new ZlibTextDecoder(bytes, maxUtf8Bytes);
    const utf8 = (zlibUtf8Decoder ??= new TextDecoder("utf-8", {
      fatal: true,
      ignoreBOM: true,
    }));
    const parts: string[] = [];
    try {
      for (;;) {
        const chunk = decoder.readChunk(ZLIB_DECODE_CHUNK_BYTES);
        if (chunk.byteLength === 0) break;
        parts.push(utf8.decode(chunk, { stream: true }));
      }
      const tail = utf8.decode();
      if (tail.length > 0) parts.push(tail);
      return parts.length === 1 ? (parts[0] ?? "") : parts.join("");
    } catch (err) {
      // Discard the streaming decoder after a fatal error so no buffered bytes leak into the next
      // decompression call.
      zlibUtf8Decoder = null;
      throw err;
    } finally {
      decoder.free();
    }
  },
});

export interface ScannedScript {
  src: string | null;
  kind: "classic" | "module";
  defer: boolean;
  async: boolean;
  body: string;
  crossOrigin: string | null;
  integrity: string | null;
  nonce: string | null;
  scriptDomIndex: number;
}

export interface ScannedIframe {
  src: string | null;
  srcdoc: string | null;
  sandbox: string | null;
  name: string | null;
  id: string | null;
  loading: string | null;
  docOrderIndex: number;
}

export interface ScannedModulePreload {
  href: string;
  nonce: string | null;
  integrity: string | null;
  crossOrigin?: string | null;
}

export interface DocScan {
  title: string;
  baseHref: string | null;
  metaCsp: string[];
  importMaps: Array<{
    body: string;
    scriptDomIndex: number;
    baseHref: string | null;
    nonce: string | null;
  }>;
  scripts: ScannedScript[];
  iframes: ScannedIframe[];
  modulePreloads: ScannedModulePreload[];
  source?: NavigateSourceScan;
}

// UTF-16 units encoded per scan push, and raw UTF-8 bytes pushed per chunk.
const SCAN_CHUNK_UNITS = 32 * 1024;
const SCAN_CHUNK_BYTES = 64 * 1024;

/**
 * Scans `html` a chunk at a time: wasm memory never shrinks, so passing the page whole kept its
 * size in the engine for the session. Accepts UTF-8 bytes directly to avoid re-encoding strings.
 */
export function scanDocument(html: string | Uint8Array): DocScan {
  ensureInit();
  const scanner = new DocScanner();
  try {
    if (typeof html === "string") {
      forEachUtf8Chunk(html, SCAN_CHUNK_UNITS, (bytes) => scanner.push(bytes));
    } else {
      forEachUtf8ByteChunk(html, SCAN_CHUNK_BYTES, (bytes) => scanner.push(bytes));
    }
  } catch (error) {
    scanner.free();
    throw error;
  }
  // `finishParts` consumes the scanner: JSON with inline bodies blanked, plus those bodies.
  const [metaJson, bodies] = scanner.finishParts() as [string, Array<string | undefined>];
  const scan = JSON.parse(metaJson) as DocScan;
  if (bodies.length !== scan.scripts.length) {
    throw new Error(
      `DocScanner.finishParts length mismatch: ${bodies.length} bodies for ${scan.scripts.length} scripts`,
    );
  }
  for (let i = 0; i < bodies.length; i += 1) {
    const body = bodies[i];
    const script = scan.scripts[i];
    if (body !== undefined && script !== undefined) script.body = body;
  }
  return scan;
}

export type ParsedStyleSheetRules = ParsedStyleSheet["rules"];

// Stylesheet text the page cannot read is parsed here, in the engine's own realm, so no page
// hook can observe the argument or the rules the parser builds.
export function parseStyleSheetRules(css: string): ParsedStyleSheetRules {
  ensureInit();
  return ks_parse_stylesheet_structured(css).rules;
}

export function renderHtmlToImage(
  html: string,
  baseUrl: string,
  width: number,
  height: number,
  format: "png" | "jpeg" | "webp",
  quality: number,
): Uint8Array {
  ensureInit();
  return ks_render_html_to_image(html, baseUrl, width, height, format, quality);
}

export function stripFontForShaping(bytes: Uint8Array): Uint8Array | undefined {
  ensureInit();
  return ks_strip_font_for_shaping(bytes);
}

export type { DomHandle };
export type { KsNodeInfo } from "kitesurf-core";

export interface ParentScriptDescriptor {
  src: string | null;
  kind: "classic" | "module";
  defer: boolean;
  async: boolean;
  body: string;
  prefetchedSource?: string;
  prefetchError?: string;
  resolvedSrc?: string;
  crossOrigin?: string | null;
  integrity?: string | null;
  nonce?: string | null;
  blocked?: { reason: string; message: string };
  injected?: boolean;
  scriptDomIndex?: number;
}

export function extractScriptDescriptorsFromDom(dom: DomHandle | null): ParentScriptDescriptor[] {
  if (!dom) return [];
  let ids: Int32Array | number[];
  try {
    ids = dom.querySelectorAll("script");
  } catch {
    return [];
  }
  const out: ParentScriptDescriptor[] = [];
  for (let i = 0; i < ids.length; i++) {
    const id = ids[i];
    if (typeof id !== "number") continue;
    let info: { attributes?: string[] } | null = null;
    try {
      info = dom.nodeInfo(id) as { attributes?: string[] } | null;
    } catch {
      continue;
    }
    const flat = (info && info.attributes) || [];
    const attrs: Record<string, string> = {};
    for (let j = 0; j + 1 < flat.length; j += 2) {
      const k = flat[j];
      const v = flat[j + 1];
      if (typeof k !== "string" || typeof v !== "string") continue;
      attrs[k.toLowerCase()] = v;
    }
    const rawType = (attrs.type || "").trim().toLowerCase();
    if (
      rawType !== "" &&
      rawType !== "text/javascript" &&
      rawType !== "application/javascript" &&
      rawType !== "module"
    ) {
      continue;
    }
    // A browser that runs modules skips a classic script marked nomodule (scan.rs agrees).
    if (rawType !== "module" && "nomodule" in attrs) continue;
    const src = attrs.src ? String(attrs.src).trim() : "";
    let body = "";
    if (!src) {
      try {
        body = dom.textContent(id) ?? "";
      } catch {
        body = "";
      }
    }
    if (!src && (!body || !body.trim())) continue;
    out.push({
      src: src || null,
      kind: rawType === "module" ? "module" : "classic",
      defer: "defer" in attrs,
      async: "async" in attrs,
      body,
      crossOrigin: "crossorigin" in attrs ? String(attrs.crossorigin ?? "") : null,
      integrity: attrs.integrity?.trim() ? attrs.integrity.trim() : null,
      nonce: attrs.nonce ? attrs.nonce : null,
      scriptDomIndex: i,
    });
  }
  return out;
}

export interface EngineUaFontProfile {
  faces: string[];
  serifOnDemand: boolean;
  latinFallback: boolean;
}

const uaFontProfileCache = new Map<string, EngineUaFontProfile>();

export function getUaFontProfile(name: string): EngineUaFontProfile | null {
  const cached = uaFontProfileCache.get(name);
  if (cached !== undefined) return cached;
  ensureInit();
  const raw = ks_ua_font_profile(name);
  if (!raw) return null;
  const parsed: unknown = JSON.parse(raw);
  if (
    typeof parsed === "object" &&
    parsed !== null &&
    "faces" in parsed &&
    Array.isArray(parsed.faces) &&
    parsed.faces.every((f): f is string => typeof f === "string")
  ) {
    const profile: EngineUaFontProfile = {
      faces: parsed.faces,
      serifOnDemand: "serifOnDemand" in parsed && parsed.serifOnDemand === true,
      latinFallback: "latinFallback" in parsed && parsed.latinFallback === true,
    };
    uaFontProfileCache.set(name, profile);
    return profile;
  }
  return null;
}
