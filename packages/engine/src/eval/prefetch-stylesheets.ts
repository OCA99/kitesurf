// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Prefetches render-blocking <link rel="stylesheet"> resources during Page.navigate
// in parallel with script prefetching and module walking, handing completed responses
// once to PageScript's session outbound.

import type { SessionOutboundRequest } from "@kitesurf/jsrpc-types/page-script";
import { anyInterceptionMatches } from "../cdp/fetch-interception.ts";
import {
  declaredOverCap,
  MAX_CONNECTION_READ_BYTES,
  MAX_STYLESHEET_BYTES,
  readCappedBudgeted,
} from "../read-capped.ts";
import { rpcSafeResponse, type SandboxOutboundOverride } from "./outbound.ts";

const MAX_PREFETCH_STYLESHEETS = 24;
const MAX_PRELOAD_SCRIPTS = 48;
const MAX_PREFETCH_TOTAL_BYTES = 4 * 1024 * 1024;
const MAX_PREFETCH_CONCURRENCY = 8;
const PREFETCH_TIMEOUT_MS = 10_000;
const MAX_SCAN_HTML_CHARS = 4 * 1024 * 1024;

export interface ScannedStylesheetLink {
  url: string;
  corsMode: "cors" | "no-cors";
}

export interface PrefetchedStylesheets {
  take(req: SessionOutboundRequest): Promise<Response | null> | null;
  cancel(): void;
}

type CachedStylesheet =
  | {
      status: number;
      headers: Array<[string, string]>;
      bytes: Uint8Array;
      stream: null;
    }
  | {
      status: number;
      headers: Array<[string, string]>;
      bytes: null;
      stream: ReadableStream<Uint8Array>;
    };

function extractStylesheetHeaders(resp: Response): Array<[string, string]> {
  const respHeaders: Array<[string, string]> = [];
  resp.headers.forEach((v, k) => {
    const lowerKey = k.toLowerCase();
    if (lowerKey === "set-cookie" || lowerKey === "set-cookie2") return;
    respHeaders.push([k, v]);
  });
  return respHeaders;
}

const NAMED_HTML_REFS = new Map([
  ["&amp;", "&"],
  ["&lt;", "<"],
  ["&gt;", ">"],
  ["&quot;", '"'],
]);

// One pass, like the HTML tokenizer: a reference produced by decoding is never rescanned, so
// `&#38;amp;` decodes to `&amp;` and not to `&`.
function decodeHtmlAttr(raw: string): string {
  if (!raw.includes("&")) return raw;
  return raw.replace(
    /&(?:#(?:x([0-9a-fA-F]+)|([0-9]+))|amp|lt|gt|quot);/g,
    (match, hex?: string, dec?: string) => {
      if (hex !== undefined || dec !== undefined) {
        const cp = hex !== undefined ? Number.parseInt(hex, 16) : Number.parseInt(dec ?? "", 10);
        if (!Number.isFinite(cp) || cp <= 0 || cp > 0x10ffff) return match;
        try {
          return String.fromCodePoint(cp);
        } catch {
          return match;
        }
      }
      return NAMED_HTML_REFS.get(match) ?? match;
    },
  );
}

function parseLinkAttributes(tag: string): Map<string, string> {
  const attrs = new Map<string, string>();
  let pos = 5; // skip "<link"
  const len = tag.length;
  while (pos < len) {
    while (pos < len && /[\s/]/.test(tag[pos] ?? "")) pos++;
    if (pos >= len || tag[pos] === ">") break;
    const nameStart = pos;
    while (pos < len && !/[\s=/>]/.test(tag[pos] ?? "")) pos++;
    const name = tag.slice(nameStart, pos).toLowerCase();
    if (!name) {
      pos++;
      continue;
    }
    while (pos < len && /\s/.test(tag[pos] ?? "")) pos++;
    let value = "";
    if (tag[pos] === "=") {
      pos++;
      while (pos < len && /\s/.test(tag[pos] ?? "")) pos++;
      const quote = tag[pos];
      if (quote === '"' || quote === "'") {
        const end = tag.indexOf(quote, pos + 1);
        if (end < 0) break;
        value = tag.slice(pos + 1, end);
        pos = end + 1;
      } else {
        const valStart = pos;
        while (pos < len && !/[\s>]/.test(tag[pos] ?? "")) pos++;
        value = tag.slice(valStart, pos);
      }
    }
    if (!attrs.has(name)) attrs.set(name, decodeHtmlAttr(value));
  }
  return attrs;
}

function isRenderBlockingMedia(media: string | undefined): boolean {
  if (!media) return true;
  const trimmed = media.trim().toLowerCase();
  return trimmed === "" || trimmed === "all" || trimmed === "screen";
}

function normalizeCrossOrigin(raw: string | undefined): "cors" | "no-cors" {
  // Matches blitz-dom's ks-cors parameter: any crossorigin attribute selects "cors",
  // while its absence selects "no-cors".
  return raw === undefined ? "no-cors" : "cors";
}

function isTagBoundary(ch: number): boolean {
  return (
    ch === 0x20 ||
    ch === 0x09 ||
    ch === 0x0a ||
    ch === 0x0c ||
    ch === 0x0d ||
    ch === 0x2f ||
    ch === 0x3e
  );
}

function matchesTagNameAt(html: string, start: number, lowerName: string): boolean {
  const n = lowerName.length;
  if (start + n >= html.length) return false;
  for (let i = 0; i < n; i++) {
    if ((html.charCodeAt(start + i) | 0x20) !== lowerName.charCodeAt(i)) return false;
  }
  return isTagBoundary(html.charCodeAt(start + n));
}

const RAW_BLOCK_CLOSE: ReadonlyArray<readonly [string, RegExp | null]> = [
  ["script", /<\/script/gi],
  ["style", /<\/style/gi],
  ["noscript", /<\/noscript/gi],
  ["textarea", /<\/textarea/gi],
  ["title", /<\/title/gi],
  ["xmp", /<\/xmp/gi],
  ["iframe", /<\/iframe/gi],
  ["noembed", /<\/noembed/gi],
  ["noframes", /<\/noframes/gi],
  ["plaintext", null],
];

function skipRawBlock(html: string, from: number, limit: number, closeRe: RegExp | null): number {
  if (!closeRe) return limit;
  closeRe.lastIndex = from;
  const end = closeRe.exec(html);
  if (!end || end.index >= limit) return limit;
  const gt = html.indexOf(">", end.index + end[0].length);
  return gt < 0 || gt >= limit ? limit : gt + 1;
}

function findTagEnd(html: string, from: number, limit: number): number {
  let pos = from;
  while (pos < limit) {
    const ch = html.charCodeAt(pos);
    if (ch === 0x3e) return pos;
    if (ch === 0x22 || ch === 0x27) {
      const end = html.indexOf(ch === 0x22 ? '"' : "'", pos + 1);
      if (end < 0 || end >= limit) return -1;
      pos = end + 1;
      continue;
    }
    pos++;
  }
  return -1;
}

function skipTemplateBlock(html: string, from: number, limit: number): number {
  let depth = 1;
  let pos = from;
  while (pos < limit && depth > 0) {
    const lt = html.indexOf("<", pos);
    if (lt < 0 || lt >= limit) return limit;
    const c1 = html.charCodeAt(lt + 1);
    if (c1 === 0x2f && matchesTagNameAt(html, lt + 2, "template")) {
      const gt = html.indexOf(">", lt + 10);
      if (gt < 0 || gt >= limit) return limit;
      depth--;
      pos = gt + 1;
      continue;
    }
    if ((c1 | 0x20) === 0x74 && matchesTagNameAt(html, lt + 1, "template")) {
      const gt = findTagEnd(html, lt + 9, limit);
      if (gt < 0) return limit;
      depth++;
      pos = gt + 1;
      continue;
    }
    pos = lt + 1;
  }
  return pos;
}

function advancePastMarkupAt(html: string, lt: number, limit: number): number {
  if (html.startsWith("<!--", lt)) {
    const end = html.indexOf("-->", lt + 4);
    return end < 0 || end >= limit ? limit : end + 3;
  }
  const c1 = html.charCodeAt(lt + 1) | 0x20;
  if (c1 === 0x74 && matchesTagNameAt(html, lt + 1, "template")) {
    const gt = findTagEnd(html, lt + 9, limit);
    return gt < 0 ? limit : skipTemplateBlock(html, gt + 1, limit);
  }
  for (const [name, closeRe] of RAW_BLOCK_CLOSE) {
    if (matchesTagNameAt(html, lt + 1, name)) {
      return skipRawBlock(html, lt + 1 + name.length, limit, closeRe);
    }
  }
  const gt = findTagEnd(html, lt + 1, limit);
  return gt < 0 ? -1 : gt + 1;
}

const LINK_OPEN_RE = /<link(?=[\t\n\f\r />])/gi;

function forEachLinkTag(html: string, visit: (attrs: Map<string, string>) => boolean | void): void {
  const limit = Math.min(html.length, MAX_SCAN_HTML_CHARS);
  if (limit === 0) return;

  // Advance the full-markup cursor only up to each `<link` match so body markup after the
  // last `<link>` is skipped by V8's regex engine with zero lowercase string allocation.
  let cursor = 0;
  LINK_OPEN_RE.lastIndex = 0;
  for (let match = LINK_OPEN_RE.exec(html); match !== null; match = LINK_OPEN_RE.exec(html)) {
    const pos = match.index;
    if (pos >= limit) break;
    if (pos < cursor) continue;

    while (cursor < pos) {
      const lt = html.indexOf("<", cursor);
      if (lt < 0 || lt >= pos) {
        cursor = pos;
        break;
      }
      const next = advancePastMarkupAt(html, lt, limit);
      if (next < 0) return;
      cursor = next;
    }

    if (cursor !== pos) continue;
    const gt = findTagEnd(html, pos + 5, limit);
    if (gt < 0) break;
    cursor = gt + 1;
    if (visit(parseLinkAttributes(html.slice(pos, gt + 1))) === false) break;
  }
}

export interface ScannedLinkPrefetches {
  stylesheets: ScannedStylesheetLink[];
  preloadScripts: string[];
}

/** Extracts render-blocking stylesheets and `<link rel="preload" as="script">` URLs in one pass. */
export function scanLinkPrefetches(html: string, baseUrl: string): ScannedLinkPrefetches {
  const stylesheets: ScannedStylesheetLink[] = [];
  const preloadScripts: string[] = [];
  const seenStylesheets = new Set<string>();
  const seenPreloads = new Set<string>();
  forEachLinkTag(html, (attrs) => {
    const relTokens = (attrs.get("rel") ?? "").trim().toLowerCase().split(/\s+/);
    if (
      stylesheets.length < MAX_PREFETCH_STYLESHEETS &&
      !attrs.has("disabled") &&
      relTokens.includes("stylesheet") &&
      !relTokens.includes("alternate") &&
      isRenderBlockingMedia(attrs.get("media"))
    ) {
      const resolved = resolveHttpLinkUrl(attrs.get("href"), baseUrl);
      if (resolved) {
        const corsMode = normalizeCrossOrigin(attrs.get("crossorigin"));
        const key = `${resolved}\0${corsMode}`;
        if (!seenStylesheets.has(key)) {
          seenStylesheets.add(key);
          stylesheets.push({ url: resolved, corsMode });
        }
      }
    }
    if (
      preloadScripts.length < MAX_PRELOAD_SCRIPTS &&
      relTokens.includes("preload") &&
      (attrs.get("as") ?? "").trim().toLowerCase() === "script"
    ) {
      const resolved = resolveHttpLinkUrl(attrs.get("href"), baseUrl);
      if (resolved && !seenPreloads.has(resolved)) {
        seenPreloads.add(resolved);
        preloadScripts.push(resolved);
      }
    }
    if (
      stylesheets.length >= MAX_PREFETCH_STYLESHEETS &&
      preloadScripts.length >= MAX_PRELOAD_SCRIPTS
    ) {
      return false;
    }
  });
  return { stylesheets, preloadScripts };
}

function resolveHttpLinkUrl(href: string | undefined, baseUrl: string): string | null {
  const trimmed = href?.trim();
  if (!trimmed) return null;
  let resolved: URL;
  try {
    resolved = new URL(trimmed, baseUrl);
  } catch {
    return null;
  }
  if (
    (resolved.protocol !== "http:" && resolved.protocol !== "https:") ||
    resolved.hostname === "kitesurf.local"
  ) {
    return null;
  }
  return resolved.href;
}

/**
 * Extracts render-blocking `<link rel="stylesheet">` URLs in document order, skipping
 * comments, quoted tag attributes, and rawtext/RCDATA/template/noscript blocks.
 */
export function scanStylesheetLinks(html: string, baseUrl: string): ScannedStylesheetLink[] {
  return scanLinkPrefetches(html, baseUrl).stylesheets;
}

/**
 * Extracts `<link rel="preload" as="script">` URLs in document order using the same safe tag
 * scanner so runtime-inserted preloaded chunks can be speculatively baked into V8 on cold visits.
 */
export function scanPreloadScriptLinks(html: string, baseUrl: string): string[] {
  return scanLinkPrefetches(html, baseUrl).preloadScripts;
}

function cspMayRestrictStyles(cspHeaders: readonly string[]): boolean {
  for (const policy of cspHeaders) {
    if (/\b(?:style-src|style-src-elem|default-src)\b/i.test(policy)) return true;
  }
  return false;
}

function requestHeader(headers: Array<[string, string]>, name: string): string {
  const lower = name.toLowerCase();
  for (const [k, v] of headers) {
    if (k.toLowerCase() === lower) return v;
  }
  return "";
}

export interface StartStylesheetPrefetchOptions {
  html: string;
  baseUrl: string;
  scannedLinks?: readonly ScannedStylesheetLink[];
  pageUrl: string;
  pageOrigin: string;
  connectionId: string;
  mainFrameId: string;
  mainLoaderId: string;
  extraHeaders: Record<string, string>;
  cookieKey: string;
  referrerPolicy?: string;
  cspHeaders: readonly string[];
  sandboxOutbound: SandboxOutboundOverride;
}

/**
 * Starts best-effort fetches for render-blocking `<link rel="stylesheet">` tags in parallel
 * with script prefetching and module walking. Each entry is consumed at most once.
 */
export function startStylesheetPrefetch(
  opts: StartStylesheetPrefetchOptions,
): PrefetchedStylesheets | null {
  if (cspMayRestrictStyles(opts.cspHeaders)) return null;
  const links = opts.scannedLinks ?? scanStylesheetLinks(opts.html, opts.baseUrl);
  if (links.length === 0) return null;

  const connectionId = opts.connectionId;
  const eligible = connectionId
    ? links.filter((l) => !anyInterceptionMatches(connectionId, l.url, "Stylesheet"))
    : links;
  if (eligible.length === 0) return null;

  const outbound = opts.sandboxOutbound.parent({
    pageOrigin: opts.pageOrigin,
    pageUrl: opts.pageUrl,
    referrerPolicy: opts.referrerPolicy,
    mainFrameId: opts.mainFrameId,
    mainLoaderId: opts.mainLoaderId,
    extraHeaders: opts.extraHeaders,
    connectionId: opts.connectionId,
    cookieKey: opts.cookieKey,
  });

  const controller = new AbortController();
  const entries = new Map<string, Promise<CachedStylesheet | null>>();
  const liveStreams = new Set<() => void>();
  let cancelled = false;
  let batchBytes = 0;
  let active = 0;
  const waiters: Array<() => void> = [];

  // Own every handed-off stream: enforce a read deadline, keep its buffered head
  // charged against batchBytes until finished/cancelled, and cancel on teardown
  // even after take() has handed the Response to PageScript.
  const ownStream = (
    raw: ReadableStream<Uint8Array>,
    charged: number,
  ): ReadableStream<Uint8Array> => {
    const reader = raw.getReader();
    let remainingCharge = charged;
    let settled = false;
    let streamCtrl: ReadableStreamDefaultController<Uint8Array> | null = null;
    const finish = (): void => {
      if (settled) return;
      settled = true;
      clearTimeout(deadline);
      liveStreams.delete(abortStream);
      if (remainingCharge > 0) {
        batchBytes -= remainingCharge;
        remainingCharge = 0;
      }
    };
    const abortStream = (): void => {
      finish();
      void reader.cancel().catch(() => {});
      try {
        streamCtrl?.error(new DOMException("Prefetch stylesheet stream cancelled", "AbortError"));
      } catch {}
    };
    const deadline = setTimeout(abortStream, PREFETCH_TIMEOUT_MS);
    liveStreams.add(abortStream);
    return new ReadableStream<Uint8Array>(
      {
        start(c) {
          streamCtrl = c;
          if (cancelled) abortStream();
        },
        async pull(c) {
          if (settled) return;
          try {
            const { done, value } = await reader.read();
            if (settled) return;
            if (done) {
              finish();
              c.close();
            } else if (value) {
              c.enqueue(value);
            }
          } catch (err) {
            finish();
            try {
              c.error(err);
            } catch {}
          }
        },
        cancel(reason) {
          finish();
          void reader.cancel(reason).catch(() => {});
        },
      },
      { highWaterMark: 0 },
    );
  };

  const acquireSlot = async (): Promise<boolean> => {
    if (controller.signal.aborted) return false;
    if (active < MAX_PREFETCH_CONCURRENCY) {
      active++;
      return true;
    }
    await new Promise<void>((resolve) => {
      const onAbort = () => resolve();
      controller.signal.addEventListener("abort", onAbort, { once: true });
      waiters.push(() => {
        controller.signal.removeEventListener("abort", onAbort);
        resolve();
      });
    });
    if (controller.signal.aborted) return false;
    active++;
    return true;
  };
  const releaseSlot = (): void => {
    active--;
    const next = waiters.shift();
    if (next) next();
  };

  for (const { url, corsMode } of eligible) {
    const key = `${url}\0${corsMode}`;
    const headers: Record<string, string> = {
      "x-kitesurf-resource-type": "Stylesheet",
      "x-kitesurf-initiator": "parser",
      "x-kitesurf-allow-cross-origin": "1",
      "x-kitesurf-stylesheet-cors": corsMode,
      // Match PageScript's trustedFetch default so cross-origin <link crossorigin> never sends
      // jar cookies and gets accepted under wildcard ACAO.
      "x-kitesurf-credentials": "same-origin",
    };
    if (opts.connectionId) headers["x-kitesurf-connection-id"] = opts.connectionId;
    if (opts.mainFrameId) headers["x-kitesurf-frame-id"] = opts.mainFrameId;
    if (opts.cookieKey) headers["x-kitesurf-cookie-key"] = opts.cookieKey;

    const promise = (async (): Promise<CachedStylesheet | null> => {
      if (!(await acquireSlot())) return null;
      const reqCtrl = new AbortController();
      const onParentAbort = () => reqCtrl.abort();
      controller.signal.addEventListener("abort", onParentAbort, { once: true });
      const timer = setTimeout(() => reqCtrl.abort(), PREFETCH_TIMEOUT_MS);
      let chargedBatch = 0;
      let kept = false;
      try {
        const resp = await outbound.fetch(
          new Request(url, { method: "GET", headers, redirect: "manual", signal: reqCtrl.signal }),
        );
        const respHeaders = extractStylesheetHeaders(resp);
        const readCap = Math.min(MAX_STYLESHEET_BYTES, MAX_PREFETCH_TOTAL_BYTES);
        if (declaredOverCap(resp.headers, readCap) || batchBytes >= MAX_PREFETCH_TOTAL_BYTES) {
          if (cancelled) {
            await resp.body?.cancel().catch(() => {});
            return null;
          }
          if (!resp.body) {
            return {
              status: resp.status,
              headers: respHeaders,
              bytes: new Uint8Array(0),
              stream: null,
            };
          }
          return {
            status: resp.status,
            headers: respHeaders,
            bytes: null,
            stream: ownStream(resp.body, 0),
          };
        }
        const got = await readCappedBudgeted(
          resp.body,
          readCap,
          opts.connectionId,
          MAX_CONNECTION_READ_BYTES,
          (delta) => {
            batchBytes += delta;
            chargedBatch += delta;
            return batchBytes <= MAX_PREFETCH_TOTAL_BYTES;
          },
        );
        if (got.bytes !== null) {
          kept = true;
          return { status: resp.status, headers: respHeaders, bytes: got.bytes, stream: null };
        }
        if (got.failure === "error") {
          await got.rest.cancel().catch(() => {});
          return null;
        }
        // Over readCap, batch budget, or connection budget: hand the page the in-flight response
        // as a stream (replayed chunks plus unread tail) so it is never fetched a second time.
        if (cancelled) {
          await got.rest.cancel().catch(() => {});
          return null;
        }
        kept = true;
        return {
          status: resp.status,
          headers: respHeaders,
          bytes: null,
          stream: ownStream(got.rest, chargedBatch),
        };
      } catch {
        return null;
      } finally {
        if (!kept && chargedBatch > 0) batchBytes -= chargedBatch;
        clearTimeout(timer);
        controller.signal.removeEventListener("abort", onParentAbort);
        releaseSlot();
      }
    })();
    entries.set(key, promise);
  }

  return {
    take(req: SessionOutboundRequest): Promise<Response | null> | null {
      if (req.method !== "GET") return null;
      if (requestHeader(req.headers, "x-kitesurf-resource-type") !== "Stylesheet") return null;
      if (requestHeader(req.headers, "x-kitesurf-initiator") !== "parser") return null;
      if (requestHeader(req.headers, "x-kitesurf-credentials") !== "same-origin") return null;
      const rawCors = requestHeader(req.headers, "x-kitesurf-stylesheet-cors");
      const corsMode = rawCors === "cors" ? "cors" : "no-cors";
      const key = `${req.url}\0${corsMode}`;
      const pending = entries.get(key);
      if (!pending) return null;
      entries.delete(key);
      return pending.then((cached) => {
        if (!cached) return null;
        const body = cached.stream ?? (cached.bytes.byteLength > 0 ? cached.bytes : null);
        return rpcSafeResponse(
          new Response(body, { status: cached.status, headers: cached.headers }),
        );
      });
    },
    cancel(): void {
      cancelled = true;
      for (const abortStream of [...liveStreams]) {
        abortStream();
      }
      liveStreams.clear();
      for (const pending of entries.values()) {
        void pending.then((cached) => {
          if (cached?.stream) void cached.stream.cancel().catch(() => {});
        });
      }
      entries.clear();
      controller.abort();
    },
  };
}
