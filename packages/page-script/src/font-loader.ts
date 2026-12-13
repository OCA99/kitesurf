// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Registers and loads fonts for core layout and text rendering.
// Fonts come from engine Static Assets through the `kitesurf-fonts` sentinel host and must be
// registered before the first DomHandle, or text renders as tofu.

import {
  register_ua_fonts,
  register_emoji_font,
  register_symbol_fonts,
  register_math_font,
  register_cjk_font,
  register_cjk_region_font,
  register_script_font,
  setFontShapingLazy,
  pendingLazyFontPaths,
  upgradeFontFace,
  finishFontUpgrade,
  uaFontProfile,
} from "./wasm-glue.js";
import { NativePromise } from "./native-scheduling.ts";
import {
  startupFontDefer,
  startupFontProfile,
  startupInlinedFonts,
  startupPixelFree,
} from "./startup-probe.ts";
import {
  CJK_REGION_SCANS,
  CJK_SCAN,
  EMOJI_BMP_SCAN,
  MATH_EXCLUSIVE,
  SCRIPT_RANGES,
  SYMBOLS2_EXCLUSIVE,
  SYMBOL_SCAN,
} from "./source-scan.ts";
import type { SourceFontScan, SourceOutlineGroups } from "@kitesurf/jsrpc-types/page-script";

let pending: Promise<void> | null = null;

// Navigation fetches its other faces beside the UA core, but they register into the context
// the core's registration creates.
async function uaFacesRegistered(): Promise<void> {
  await pending;
}

let emojiPending: Promise<void> | null = null;

const ASSET_HOST = "http://kitesurf-fonts";

// The profile's UA faces, from core so the fetched files are the assets registration records.
// `faces` follows register_ua_fonts order: sans pair, system pair, serif trio, Georgia pair.
interface UaFontProfile {
  name: string;
  faces: string[];
  serifOnDemand: boolean;
  latinFallback: boolean;
}

const UA_FACE_COUNT = 9;
const REQUIRED_UA_FACES = 2;
const SERIF_FACES = { start: 4, end: 7 };

let uaProfile: UaFontProfile | null = null;

function readUaFontProfile(name: string): UaFontProfile | null {
  const json = uaFontProfile(name);
  if (!json) return null;
  const raw: unknown = JSON.parse(json);
  if (typeof raw !== "object" || raw === null) return null;
  if (!("faces" in raw && "serifOnDemand" in raw && "latinFallback" in raw)) return null;
  const { faces, serifOnDemand, latinFallback } = raw;
  if (!Array.isArray(faces) || faces.length !== UA_FACE_COUNT) return null;
  if (!faces.every((face): face is string => typeof face === "string")) return null;
  return {
    name,
    faces,
    serifOnDemand: serifOnDemand === true,
    latinFallback: latinFallback === true,
  };
}

function activeUaFontProfile(): UaFontProfile {
  if (uaProfile) return uaProfile;
  uaProfile = readUaFontProfile(startupFontProfile);
  if (!uaProfile) {
    console.warn(`[kitesurf-fonts] unknown font profile ${JSON.stringify(startupFontProfile)}`);
    uaProfile = readUaFontProfile("noto");
  }
  if (!uaProfile) throw new Error("[kitesurf-fonts] core has no noto font profile");
  return uaProfile;
}

// The profile's face paths for this page; "" skips a face, and serif may wait for a serif family.
function uaFacePaths(wantSerif: boolean): string[] {
  const { faces, serifOnDemand } = activeUaFontProfile();
  return faces.map((path, i) =>
    serifOnDemand && !wantSerif && i >= SERIF_FACES.start && i < SERIF_FACES.end ? "" : path,
  );
}

const MONO_FONT_PATH = "/fonts/NotoSansMono.ttf";

const EMPTY_FACE = new Uint8Array(0);

function registerUaFaces(faces: Uint8Array[], mono: Uint8Array): boolean {
  const face = (i: number): Uint8Array => faces[i] ?? EMPTY_FACE;
  const ok = register_ua_fonts(
    face(0),
    face(1),
    face(2),
    face(3),
    face(4),
    face(5),
    face(6),
    face(7),
    face(8),
    mono,
    activeUaFontProfile().name,
  );
  // Latin-only `<svg><text>` registered full UA faces in Full mode; flip core to Lazy now so
  // non-Latin faces arriving after `uaFacesRegistered()` stay on `.shaping.otf`, unless an
  // upgrade already promoted the session to Full while UA faces were in flight.
  if (latinOutlinesFull && fontMode === "lazy") {
    try {
      setFontShapingLazy(true);
      coreFlippedToLazy = true;
    } catch {}
  }
  return ok;
}

const SYMBOL_FONT_PATHS = ["/fonts/NotoSansSymbols.ttf", "/fonts/NotoSansSymbols2.ttf"];

const MATH_FONT_PATH = "/fonts/NotoSansMath.ttf";

const EMOJI_FONT_PATH = "/fonts/noto-color-emoji.woff2";

const CJK_FONT_PATH = "/fonts/NotoSansCJKsc-Regular.woff2";

const EMOJI_SHAPING_PATH = "/fonts/noto-color-emoji.shaping.otf";

const CJK_SHAPING_PATH = "/fonts/NotoSansCJKsc-Regular.shaping.otf";

let cjkPending: Promise<void> | null = null;

interface CjkRegionFont {
  region: string;
  path: string;
  shapingPath: string;
  range?: RegExp;
}
const CJK_REGION_FILES: Record<string, string> = {
  JP: "NotoSansCJKjp-Regular",
  TC: "NotoSansCJKtc-Regular",
};
const CJK_REGION_FONTS: CjkRegionFont[] = CJK_REGION_SCANS.map(({ region, range }) => {
  const file = CJK_REGION_FILES[region];
  if (!file) throw new Error(`[kitesurf-fonts] no face file for CJK region ${region}`);
  return { region, path: `/fonts/${file}.woff2`, shapingPath: `/fonts/${file}.shaping.otf`, range };
});

let symbolPending: Promise<void> | null = null;
let symbols2Pending: Promise<void> | null = null;
let mathPending: Promise<void> | null = null;

let symbols2Demanded = false;

// The deferred stash fetches and registers the faces the scan wanted without the pending
// promises, so the script-text probe leaves those to it instead of fetching them twice.
function stashOwns(face: "symbols" | "symbols2" | "math"): boolean {
  return deferWants?.[face] === true;
}

function registerSymbolsIfNeeded(wantSymbols2: boolean): Promise<void> {
  if (symbolPending) return symbolPending;
  if (wantSymbols2) symbols2Demanded = true;
  symbolPending = (async () => {
    try {
      if (upgradePending) await upgradePending.catch(() => {});
      const force0 = forceFullFor({ face: "symbols" });
      const force1 = forceFullFor({ face: "symbols2" });
      const fontFetches = [
        fetchShapingOrFull(SYMBOL_FONT_PATHS[0], shapingVariant(SYMBOL_FONT_PATHS[0]), force0),
      ];
      if (wantSymbols2) {
        fontFetches.push(
          fetchShapingOrFull(SYMBOL_FONT_PATHS[1], shapingVariant(SYMBOL_FONT_PATHS[1]), force1),
        );
      }
      const fetchedFonts = await Promise.all(fontFetches);
      await uaFacesRegistered();
      let ready0 = fetchedFonts[0];
      let ready1 = wantSymbols2 ? fetchedFonts[1] : null;
      while (
        (!ready0.isFull || (ready1 !== null && !ready1.isFull)) &&
        (upgradePending !== null || fontLoaderMode() === "full")
      ) {
        [ready0, ready1] = await Promise.all([
          resolveFullFace(ready0, SYMBOL_FONT_PATHS[0]),
          ready1 !== null ? resolveFullFace(ready1, SYMBOL_FONT_PATHS[1]) : Promise.resolve(null),
        ]);
      }
      const symbols = ready0.bytes;
      const symbols2 = ready1 ? ready1.bytes : EMPTY_FACE;
      if (wantSymbols2 && force0 !== force1) {
        withFullRegistration(force0, () => register_symbol_fonts(symbols, EMPTY_FACE));
        withFullRegistration(force1, () => register_symbol_fonts(EMPTY_FACE, symbols2));
      } else {
        withFullRegistration(force0 || (wantSymbols2 && force1), () =>
          register_symbol_fonts(symbols, symbols2),
        );
      }
      console.log(
        `[kitesurf-fonts] registered ${wantSymbols2 ? 2 : 1} symbol font(s) (${symbols.byteLength + symbols2.byteLength} bytes)`,
      );
    } catch (e) {
      console.warn("[kitesurf-fonts] symbol registration failed:", String(e));
      symbolPending = null;
      throw e;
    }
  })();
  return symbolPending;
}

// Symbols 2 can arrive after Symbols: text that needs only the first face registers it, and
// a later write of Symbols-2-only text adds the second face beside it.
function registerSymbols2IfNeeded(): Promise<void> {
  if (symbols2Pending) return symbols2Pending;
  symbols2Pending = (async () => {
    try {
      if (upgradePending) await upgradePending.catch(() => {});
      if (symbolPending) await symbolPending.catch(() => {});
      const byteLength = await loadShapingFace(
        SYMBOL_FONT_PATHS[1],
        shapingVariant(SYMBOL_FONT_PATHS[1]),
        (symbols2) => {
          register_symbol_fonts(EMPTY_FACE, symbols2);
          return symbols2.byteLength;
        },
        forceFullFor({ face: "symbols2" }),
      );
      console.log(`[kitesurf-fonts] registered Symbols 2 (${byteLength} bytes)`);
    } catch (e) {
      console.warn("[kitesurf-fonts] Symbols 2 registration failed:", String(e));
      symbols2Pending = null;
      throw e;
    }
  })();
  return symbols2Pending;
}

function registerMathIfNeeded(): Promise<void> {
  if (mathPending) return mathPending;
  mathPending = (async () => {
    try {
      const byteLength = await loadShapingFace(
        MATH_FONT_PATH,
        shapingVariant(MATH_FONT_PATH),
        (math) => {
          register_math_font(math);
          return math.byteLength;
        },
        forceFullFor({ face: "math" }),
      );
      console.log(`[kitesurf-fonts] registered math face (${byteLength} bytes)`);
    } catch (e) {
      console.warn("[kitesurf-fonts] math registration failed:", String(e));
      mathPending = null;
      throw e;
    }
  })();
  return mathPending;
}

/** In-flight or settled symbol-tier registrations, for callers that drain fonts. */
export function symbolPendingPromises(): Promise<void>[] {
  const pending: Promise<void>[] = [];
  if (symbolPending) pending.push(symbolPending);
  if (symbols2Pending) pending.push(symbols2Pending);
  if (mathPending) pending.push(mathPending);
  return pending;
}

interface ScriptFont {
  tag: string;
  path: string;
  range: RegExp;
}
const SCRIPT_FONT_FILES: Record<string, string> = {
  // Noto Sans for the Latin codepoints a profile's UA faces lack; only when the profile asks.
  Latn: "NotoSans.ttf",
  Arab: "NotoSansArabic.ttf",
  Hebr: "NotoSansHebrew.ttf",
  Deva: "NotoSansDevanagari.ttf",
  Thai: "NotoSansThai.ttf",
  Beng: "NotoSansBengali.ttf",
  Taml: "NotoSansTamil.ttf",
  Ethi: "NotoSansEthiopic.ttf",
  Guru: "NotoSansGurmukhi.ttf",
  Gujr: "NotoSansGujarati.ttf",
  Knda: "NotoSansKannada.ttf",
  Mlym: "NotoSansMalayalam.ttf",
  Telu: "NotoSansTelugu.ttf",
  Sinh: "NotoSansSinhala.ttf",
  Mymr: "NotoSansMyanmar.ttf",
  Khmr: "NotoSansKhmer.ttf",
  Laoo: "NotoSansLao.ttf",
  Geor: "NotoSansGeorgian.ttf",
  Armn: "NotoSansArmenian.ttf",
  Hang: "NotoSansKR.ttf",
};
const SCRIPT_FONTS: ScriptFont[] = SCRIPT_RANGES.map(({ tag, range }) => {
  const file = SCRIPT_FONT_FILES[tag];
  if (!file) throw new Error(`[kitesurf-fonts] no face file for script ${tag}`);
  return { tag, path: `/fonts/${file}`, range };
});

const scriptPending = new Map<string, Promise<void>>();

function scriptFontActive(scriptFont: ScriptFont): boolean {
  return scriptFont.tag !== "Latn" || activeUaFontProfile().latinFallback;
}

function registerScriptIfNeeded(scriptFont: ScriptFont): Promise<void> {
  const existing = scriptPending.get(scriptFont.tag);
  if (existing) return existing;
  const registrationPromise = (async () => {
    try {
      const byteLength = await loadShapingFace(
        scriptFont.path,
        shapingVariant(scriptFont.path),
        (bytes) => {
          register_script_font(bytes, scriptFont.tag);
          return bytes.byteLength;
        },
        forceFullFor({ script: scriptFont.tag }),
      );
      console.log(`[kitesurf-fonts] registered ${scriptFont.tag} (${byteLength} bytes)`);
    } catch (e) {
      console.warn(`[kitesurf-fonts] ${scriptFont.tag} registration failed:`, String(e));
      scriptPending.delete(scriptFont.tag);
      throw e;
    }
  })();
  scriptPending.set(scriptFont.tag, registrationPromise);
  return registrationPromise;
}

async function fetchBytes(path: string): Promise<Uint8Array> {
  const inlined = startupInlinedFonts?.[path];
  if (inlined) {
    return new Uint8Array(inlined);
  }
  const response = await fetch(ASSET_HOST + path);
  if (!response.ok) {
    throw new Error(`[kitesurf-fonts] ${path}: HTTP ${response.status} ${response.statusText}`);
  }
  return new Uint8Array(await response.arrayBuffer());
}

function shapingVariant(path: string): string {
  return path.replace(/\.ttf$/, ".shaping.otf");
}

interface FetchedFace {
  bytes: Uint8Array;
  isFull: boolean;
}

async function fetchShapingOrFull(
  path: string,
  shapingPath: string,
  forceFull = false,
): Promise<FetchedFace> {
  if (fontLoaderMode() === "full" || forceFull) {
    return { bytes: await fetchBytes(path), isFull: true };
  }
  let isFull = false;
  const bytes = await fetchBytes(shapingPath).catch(() => {
    isFull = true;
    return fetchBytes(path);
  });
  return { bytes, isFull };
}

// Re-fetches full outlines if the page promoted to Full while a shaping fetch was in flight or
// parked behind UA registration, without double-fetching when fallback already loaded full bytes.
async function resolveFullFace(fetched: FetchedFace, path: string): Promise<FetchedFace> {
  if (fetched.isFull) return fetched;
  if (upgradePending) await upgradePending.catch(() => {});
  if (fontLoaderMode() === "full") return { bytes: await fetchBytes(path), isFull: true };
  return fetched;
}

// Registers one face with outlines intact while the session remains in Lazy mode for other faces.
function withFullRegistration<T>(forceFull: boolean, register: () => T): T {
  const restoreLazy = forceFull && fontMode === "lazy" && coreFlippedToLazy;
  if (restoreLazy) {
    try {
      setFontShapingLazy(false);
    } catch {}
  }
  try {
    return register();
  } finally {
    if (restoreLazy && fontMode === "lazy" && coreFlippedToLazy) {
      try {
        setFontShapingLazy(true);
      } catch {}
    }
  }
}

// Re-fetches full outlines if the page promoted while a shaping face was in flight, then runs
// `register` synchronously before any further microtask can start an upgrade.
async function registerAfterSettle<T>(
  fetched: FetchedFace,
  path: string,
  register: (bytes: Uint8Array) => T,
  forceFull = false,
): Promise<T> {
  let ready = fetched;
  while (!ready.isFull && (upgradePending !== null || fontLoaderMode() === "full")) {
    ready = await resolveFullFace(ready, path);
  }
  return withFullRegistration(forceFull, () => register(ready.bytes));
}

async function loadShapingFace<T>(
  path: string,
  shapingPath: string,
  register: (bytes: Uint8Array) => T,
  forceFull = false,
): Promise<T> {
  if (upgradePending) await upgradePending.catch(() => {});
  const ready = await fetchShapingOrFull(path, shapingPath, forceFull);
  await uaFacesRegistered();
  return registerAfterSettle(ready, path, register, forceFull);
}

let fontMode: "full" | "pixelFree" | "lazy" | null = null;
let latinOutlinesFull = false;
let svgOutlineGroups: SourceOutlineGroups | null = null;
let latinTextUpgradeTried = false;
let coreFlippedToLazy = false;

export function fontLoaderMode(): "full" | "pixelFree" | "lazy" {
  return fontMode ?? "full";
}

type OutlineGroupQuery =
  | { face: "symbols" | "symbols2" | "math" | "cjk" }
  | { region: string }
  | { script: string };

function forceFullFor(query: OutlineGroupQuery): boolean {
  if (!svgOutlineGroups) return false;
  if ("face" in query) return svgOutlineGroups[query.face];
  if ("region" in query) return svgOutlineGroups.cjkRegions.includes(query.region);
  return svgOutlineGroups.scripts.includes(query.script);
}

function outlineGroupsSparesAnyFace(scan: SourceFontScan): boolean {
  const g = scan.outlineGroups;
  if (!g) return false;
  if (scan.cjk && !g.cjk) return true;
  if (scan.cjkRegions.some((region) => !g.cjkRegions.includes(region))) return true;
  if (scan.math && !g.math) return true;
  if (scan.symbols && !g.symbols) return true;
  if (scan.symbols2 && !g.symbols2) return true;
  return SCRIPT_FONTS.some(
    (font) =>
      scan.scripts.includes(font.tag) && !g.scripts.includes(font.tag) && scriptFontActive(font),
  );
}

function decideFontMode(scan: SourceFontScan | undefined): void {
  if (fontMode !== null) return;
  if (startupPixelFree) {
    fontMode = "pixelFree";
    return;
  }
  if (scan?.outline && scan.outlineNonLatin) {
    if (outlineGroupsSparesAnyFace(scan)) {
      fontMode = "lazy";
      latinOutlinesFull = true;
      svgOutlineGroups = scan.outlineGroups ?? null;
      return;
    }
    fontMode = "full";
    return;
  }
  fontMode = "lazy";
  if (scan?.outline) {
    latinOutlinesFull = true;
    return;
  }
  try {
    setFontShapingLazy(true);
    coreFlippedToLazy = true;
  } catch {}
}

async function fetchFaceBytes(
  path: string,
  shapingPath = shapingVariant(path),
): Promise<Uint8Array> {
  const ready = await fetchShapingOrFull(path, shapingPath);
  return registerAfterSettle(ready, path, (bytes) => bytes);
}

let upgradePending: Promise<void> | null = null;
let onUpgraded: (() => void) | null = null;

export function setFontUpgradeCallback(cb: () => void): void {
  onUpgraded = cb;
}

let authorUpgradeHook: (() => Promise<void>) | null = null;

export function setAuthorFontUpgradeHook(hook: () => Promise<void>): void {
  authorUpgradeHook = hook;
}

export function upgradePendingPromise(): Promise<void> | null {
  return upgradePending;
}

export function upgradeToFullFonts(): Promise<void> | null {
  if (fontLoaderMode() !== "lazy") return upgradePending;
  if (upgradePending) return upgradePending;
  if (!coreFlippedToLazy) {
    fontMode = "full";
    latinOutlinesFull = false;
    svgOutlineGroups = null;
    upgradePending = (async () => {
      try {
        await authorUpgradeHook?.();
      } catch {}
    })();
    return upgradePending;
  }
  upgradePending = (async () => {
    const startedAt =
      typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
    let totalPaths = 0;
    let swappedCount = 0;
    let finished = false;
    const attempted = new Set<string>();
    const nextPending = (): string[] => {
      try {
        return pendingLazyFontPaths().filter((fontPath) => !attempted.has(fontPath));
      } catch {
        return [];
      }
    };
    let fontPaths = nextPending();
    for (let pass = 0; pass < 4; pass++) {
      for (const fontPath of fontPaths) attempted.add(fontPath);
      totalPaths += fontPaths.length;
      const fetchedFonts = await Promise.all(
        fontPaths.map(async (fontPath) => {
          try {
            return [fontPath, await fetchBytes(fontPath)] as const;
          } catch (e) {
            console.warn(`[kitesurf-fonts] upgrade fetch ${fontPath} failed:`, String(e));
            return [fontPath, null] as const;
          }
        }),
      );
      for (const [fontPath, fontBytes] of fetchedFonts) {
        if (!fontBytes) continue;
        try {
          if (upgradeFontFace(fontPath, fontBytes)) swappedCount++;
        } catch (e) {
          console.warn(`[kitesurf-fonts] upgrade swap ${fontPath} failed:`, String(e));
        }
      }
      if (pass === 0) {
        try {
          await authorUpgradeHook?.();
        } catch {}
      }
      try {
        finished = finishFontUpgrade();
      } catch {}
      if (finished) break;
      fontPaths = nextPending();
      if (fontPaths.length === 0) break;
    }
    if (finished) {
      fontMode = "full";
      latinOutlinesFull = false;
      svgOutlineGroups = null;
      coreFlippedToLazy = false;
    } else {
      upgradePending = null;
    }
    const finishedAt =
      typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
    console.log(
      `[kitesurf-fonts] upgraded ${swappedCount}/${totalPaths} faces to full in ${(finishedAt - startedAt).toFixed(1)}ms`,
    );
    if (swappedCount > 0) {
      try {
        onUpgraded?.();
      } catch {}
    }
  })();
  return upgradePending;
}

function registerCjkIfNeeded(): Promise<void> {
  if (cjkPending) return cjkPending;
  cjkPending = (async () => {
    try {
      const startedAt =
        typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
      const registered = await loadShapingFace(
        CJK_FONT_PATH,
        CJK_SHAPING_PATH,
        (bytes) => {
          // Core declines while the UA faces, and with them the context, are still deferred.
          if (!register_cjk_font(bytes) && fontsDeferredUnregistered()) {
            cjkPending = null;
            return -1;
          }
          return bytes.byteLength;
        },
        forceFullFor({ face: "cjk" }),
      );
      if (registered < 0) return;
      const finishedAt =
        typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
      console.log(
        `[kitesurf-fonts] registered CJK font (${registered} bytes) in ${(finishedAt - startedAt).toFixed(1)}ms`,
      );
    } catch (e) {
      console.warn("[kitesurf-fonts] CJK registration failed:", String(e));
      cjkPending = null;
      throw e;
    }
  })();
  return cjkPending;
}

const cjkRegionPending = new Map<string, Promise<void>>();

function registerCjkRegionIfNeeded(font: CjkRegionFont): Promise<void> {
  const existing = cjkRegionPending.get(font.region);
  if (existing) return existing;
  const registrationPromise = (async () => {
    try {
      const registered = await loadShapingFace(
        font.path,
        font.shapingPath,
        (bytes) => {
          if (!register_cjk_region_font(bytes, font.region) && fontsDeferredUnregistered()) {
            cjkRegionPending.delete(font.region);
            return -1;
          }
          return bytes.byteLength;
        },
        forceFullFor({ region: font.region }),
      );
      if (registered < 0) return;
      console.log(`[kitesurf-fonts] registered CJK ${font.region} font (${registered} bytes)`);
    } catch (e) {
      console.warn(`[kitesurf-fonts] CJK ${font.region} registration failed:`, String(e));
      cjkRegionPending.delete(font.region);
      throw e;
    }
  })();
  cjkRegionPending.set(font.region, registrationPromise);
  return registrationPromise;
}

function registerEmojiIfNeeded(): Promise<void> {
  if (emojiPending) return emojiPending;
  emojiPending = (async () => {
    try {
      const emoji = await fetchBytes(EMOJI_SHAPING_PATH).catch(() => fetchBytes(EMOJI_FONT_PATH));
      await uaFacesRegistered();
      register_emoji_font(emoji);
      console.log(`[kitesurf-fonts] registered color emoji (${emoji.byteLength} bytes)`);
    } catch (e) {
      console.warn("[kitesurf-fonts] emoji registration failed:", String(e));
      emojiPending = null;
      throw e;
    }
  })();
  return emojiPending;
}

export function emojiPendingPromise(): Promise<void> | null {
  return emojiPending;
}

export function cjkPendingPromise(): Promise<void> | null {
  return cjkPending;
}

export function scriptPendingPromises(): Promise<void>[] {
  return [...scriptPending.values(), ...cjkRegionPending.values()];
}

interface ScriptTextProbe {
  nonLatinTextWrites?(): number;
  svgNonLatinTextWrites?(): number;
  textUsesCodepoints?(ranges: Uint32Array): boolean;
}

let nonLatinWritesSeen = 0;
let navigateSvgNonLatinWrites = 0;

// Set from the navigation's scan: the source names text by reference the scan cannot decode.
let probeParsedText = false;

function noteScan(scan: SourceFontScan | undefined): void {
  probeParsedText = !!scan?.namedRefs;
}

function classRanges(unicodeRange: RegExp): Uint32Array {
  const out: number[] = [];
  for (const match of unicodeRange.source.matchAll(/\\u([0-9A-F]{4})(?:-\\u([0-9A-F]{4}))?/gi)) {
    const start = Number.parseInt(match[1], 16);
    out.push(start, match[2] ? Number.parseInt(match[2], 16) : start);
  }
  return Uint32Array.from(out);
}
const CJK_RANGES = classRanges(CJK_SCAN);
const CJK_REGION_RANGES = CJK_REGION_FONTS.flatMap((font) =>
  font.range ? [{ font, ranges: classRanges(font.range) }] : [],
);
const EMOJI_RANGES = Uint32Array.from([...classRanges(EMOJI_BMP_SCAN), 0x1f000, 0x1ffff]);
const SYMBOL_RANGES = classRanges(SYMBOL_SCAN);
const SYMBOLS2_RANGES = classRanges(SYMBOLS2_EXCLUSIVE);
const MATH_RANGES = classRanges(MATH_EXCLUSIVE);
const SCRIPT_FACE_RANGES = SCRIPT_FONTS.map((scriptFont) => ({
  scriptFont,
  ranges: classRanges(scriptFont.range),
}));

// Parsed text normally counts as seen, since the source scan already chose its faces. Text
// written as named references is the exception: the next paint probes it.
export function noteNavigateText(dom: ScriptTextProbe): void {
  const writes = dom.nonLatinTextWrites?.() ?? 0;
  navigateSvgNonLatinWrites = dom.svgNonLatinTextWrites?.() ?? 0;
  nonLatinWritesSeen = probeParsedText ? -1 : writes;
}

export function demandFacesForScriptText(dom: ScriptTextProbe): void {
  if (!dom.nonLatinTextWrites || !dom.textUsesCodepoints) return;
  const writes = dom.nonLatinTextWrites();
  const svgWrites = dom.svgNonLatinTextWrites?.() ?? 0;
  const needsSvgUpgrade =
    latinOutlinesFull && !latinTextUpgradeTried && svgWrites !== navigateSvgNonLatinWrites;
  if (writes === nonLatinWritesSeen && !needsSvgUpgrade) return;
  nonLatinWritesSeen = writes;
  const tasks: Promise<void>[] = [];
  // A page with static Latin `<svg><text>` stayed in Lazy mode for non-Latin faces; promote to
  // Full once if scripts write non-Latin text inside an `<svg>` subtree so usvg gets outlines.
  if (needsSvgUpgrade) {
    latinTextUpgradeTried = true;
    const upgrade = upgradeToFullFonts();
    if (upgrade) tasks.push(upgrade);
  }
  if (!cjkPending && dom.textUsesCodepoints(CJK_RANGES)) {
    tasks.push(registerCjkIfNeeded());
  }
  for (const { font, ranges } of CJK_REGION_RANGES) {
    if (!cjkRegionPending.has(font.region) && dom.textUsesCodepoints(ranges)) {
      tasks.push(registerCjkRegionIfNeeded(font));
    }
  }
  if (!emojiPending && dom.textUsesCodepoints(EMOJI_RANGES)) {
    tasks.push(registerEmojiIfNeeded());
  }
  for (const { scriptFont, ranges } of SCRIPT_FACE_RANGES) {
    if (
      !scriptPending.has(scriptFont.tag) &&
      scriptFontActive(scriptFont) &&
      dom.textUsesCodepoints(ranges)
    ) {
      tasks.push(registerScriptIfNeeded(scriptFont));
    }
  }
  // The symbol tier: the source scan misses text written as named references or built by
  // scripts, so the probe demands the faces from the document's own codepoints.
  if (!symbolPending && !stashOwns("symbols") && dom.textUsesCodepoints(SYMBOL_RANGES)) {
    tasks.push(registerSymbolsIfNeeded(dom.textUsesCodepoints(SYMBOLS2_RANGES)));
  } else if (
    !symbols2Demanded &&
    !symbols2Pending &&
    !stashOwns("symbols2") &&
    dom.textUsesCodepoints(SYMBOLS2_RANGES)
  ) {
    tasks.push(registerSymbols2IfNeeded());
  }
  if (!mathPending && !stashOwns("math") && dom.textUsesCodepoints(MATH_RANGES)) {
    tasks.push(registerMathIfNeeded());
  }
  if (tasks.length === 0) return;
  void NativePromise.all(tasks.map((task) => task.catch(() => {}))).then(() => onUpgraded?.());
}

let forceMono = false;

export function forceMonoFace(): void {
  forceMono = true;
}

function computeFontWants(scan?: SourceFontScan): {
  symbols: boolean;
  symbols2: boolean;
  math: boolean;
  emoji: boolean;
  cjk: boolean;
  cjkRegions: CjkRegionFont[];
  mono: boolean;
  serif: boolean;
  scripts: ScriptFont[];
} {
  return {
    symbols: !!scan?.symbols,
    symbols2: !!scan?.symbols2,
    math: !!scan?.math,
    emoji: !!scan?.emoji,
    cjk: !!scan?.cjk,
    cjkRegions: scan
      ? CJK_REGION_FONTS.filter(({ region }) => scan.cjkRegions.includes(region))
      : [],
    mono: forceMono || !!scan?.mono,
    serif: !!scan?.serif,
    scripts: scan
      ? SCRIPT_FONTS.filter((font) => scan.scripts.includes(font.tag) && scriptFontActive(font))
      : [],
  };
}

// The faces the scan wants beyond the UA core. Parsing needs none, so each registers when it lands
// after the core, before or after the DomHandle exists; their settling reshapes the document.
let scanFaces: Promise<void> | null = null;

export async function ensureFontsRegistered(scan?: SourceFontScan): Promise<void> {
  decideFontMode(scan);
  noteScan(scan);
  const wants = computeFontWants(scan);
  const wantSymbols = wants.symbols;
  const wantSymbols2 = wants.symbols2;
  const wantMath = wants.math;
  const wantEmoji = wants.emoji;
  const wantCjk = wants.cjk;
  const wantMono = wants.mono;
  const wantSerif = wants.serif;

  if (!pending) {
    pending = (async () => {
      const startedAt =
        typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
      try {
        // Only the sans pair is required; any other face settles empty and its generics use sans.
        const fetchCore = (path: string): Promise<Uint8Array> =>
          latinOutlinesFull ? fetchBytes(path) : fetchFaceBytes(path);
        const optional = (path: string): Promise<Uint8Array> =>
          fetchCore(path).catch((e) => {
            console.warn(`[kitesurf-fonts] ${path} fetch failed:`, String(e));
            return EMPTY_FACE;
          });
        const [core, mono] = await Promise.all([
          Promise.all(
            uaFacePaths(wantSerif).map((path, i) => {
              if (!path) return EMPTY_FACE;
              return i < REQUIRED_UA_FACES ? fetchCore(path) : optional(path);
            }),
          ),
          wantMono ? optional(MONO_FONT_PATH) : EMPTY_FACE,
        ]);

        registerUaFaces(core, mono);

        const completedAt =
          typeof performance !== "undefined" && performance.now ? performance.now() : Date.now();
        const faces = [...core, mono].filter((bytes) => bytes.byteLength > 0);
        const totalBytes = faces.reduce((sum, bytes) => sum + bytes.byteLength, 0);
        console.log(
          `[kitesurf-fonts] registered ${faces.length} Latin UA fonts (${activeUaFontProfile().name}, ${totalBytes} bytes) in ${(completedAt - startedAt).toFixed(1)}ms`,
        );
      } catch (e) {
        console.warn("[kitesurf-fonts] registration failed:", String(e));
        pending = null;
        throw e;
      }
    })();
  }

  // Issued after the core's fetches, so they queue behind them, and sent with them when the
  // core is awaited; workerd sends no request until the page yields.
  const tasks: Promise<void>[] = [];
  if (wantSymbols) tasks.push(registerSymbolsIfNeeded(wantSymbols2).catch(() => {}));
  if (wantMath) tasks.push(registerMathIfNeeded().catch(() => {}));
  if (wantEmoji) tasks.push(registerEmojiIfNeeded().catch(() => {}));
  if (wantCjk) tasks.push(registerCjkIfNeeded().catch(() => {}));
  for (const font of wants.cjkRegions) {
    tasks.push(registerCjkRegionIfNeeded(font).catch(() => {}));
  }
  for (const scriptFont of wants.scripts) {
    tasks.push(registerScriptIfNeeded(scriptFont).catch(() => {}));
  }
  scanFaces = tasks.length ? NativePromise.all(tasks).then(() => onUpgraded?.()) : null;
  try {
    await pending;
  } catch {}
}

// Navigation holds its first script and its first layout on these, so both still see every
// face the scan asked for, as they did when parsing waited for them.
export function scanFacesPending(): Promise<void> | null {
  return scanFaces;
}

let deferStarted = false;
let deferDemandArmed = false;
let deferCoreRegistered = false;
let deferCoreFailed = false;
let deferDegradedReads = 0;
let deferFetchSettled: Promise<void> | null = null;
let deferWants: ReturnType<typeof computeFontWants> | null = null;
const deferRegistered = new Set<string>();
let deferCorePaths: string[] = [];
const deferStash: {
  core: (Uint8Array | null)[];
  mono: Uint8Array | null;
  symbols: Uint8Array | null;
  symbols2: Uint8Array | null;
  math: Uint8Array | null;
  emoji: Uint8Array | null;
  cjk: Uint8Array | null;
  cjkRegions: Map<CjkRegionFont["region"], Uint8Array>;
  scripts: Map<string, Uint8Array>;
} = {
  core: [],
  mono: null,
  symbols: null,
  symbols2: null,
  math: null,
  emoji: null,
  cjk: null,
  cjkRegions: new Map(),
  scripts: new Map(),
};

export function fontsDeferredUnregistered(): boolean {
  return deferStarted && !deferCoreRegistered;
}

export function deferredDegradedReads(): number {
  return deferDegradedReads;
}

const deferSettledEmpty = new Set<string>();

function deferCoreBytesReady(): boolean {
  if (!deferWants) return false;
  const coreReady = deferCorePaths.every(
    (path, i) => !path || deferStash.core[i] || deferSettledEmpty.has(path),
  );
  if (!coreReady) return false;
  if (deferWants.mono && !deferStash.mono && !deferSettledEmpty.has("mono")) return false;
  return true;
}

function tryRegisterDeferred(): boolean {
  const wants = deferWants;
  if (!wants || deferCoreFailed) return false;
  if (!deferCoreRegistered) {
    if (!deferCoreBytesReady()) return false;
    try {
      const registered = registerUaFaces(
        deferStash.core.map((bytes) => bytes ?? EMPTY_FACE),
        deferStash.mono ?? EMPTY_FACE,
      );
      deferCoreRegistered = true;
      // Completed handoffs no longer need their JS staging buffers.
      if (registered) {
        deferStash.core.fill(null);
        deferStash.mono = null;
      }
      console.log("[kitesurf-fonts] deferred: registered Latin UA core on demand");
    } catch (e) {
      console.warn("[kitesurf-fonts] deferred core registration failed:", String(e));
      deferCoreFailed = true;
      return false;
    }
  }
  const group = (name: string, run: () => void): void => {
    if (deferRegistered.has(name)) return;
    deferRegistered.add(name);
    try {
      run();
    } catch (e) {
      console.warn(`[kitesurf-fonts] deferred ${name} registration failed:`, String(e));
    }
  };
  const { symbols, symbols2, math, emoji, cjk } = deferStash;
  if (wants.symbols && symbols && (!wants.symbols2 || symbols2)) {
    group("symbols", () => {
      if (register_symbol_fonts(symbols, symbols2 ?? new Uint8Array(0))) {
        deferStash.symbols = null;
        deferStash.symbols2 = null;
      }
    });
  }
  if (wants.math && math) {
    group("math", () => {
      if (register_math_font(math)) deferStash.math = null;
    });
  }
  if (wants.emoji && emoji) {
    group("emoji", () => {
      if (register_emoji_font(emoji)) deferStash.emoji = null;
    });
  }
  if (wants.cjk && cjk) {
    group("cjk", () => {
      if (register_cjk_font(cjk)) deferStash.cjk = null;
    });
  }
  for (const [region, bytes] of deferStash.cjkRegions) {
    group(`cjk:${region}`, () => {
      if (register_cjk_region_font(bytes, region)) deferStash.cjkRegions.delete(region);
    });
  }
  for (const [tag, bytes] of deferStash.scripts) {
    group(`script:${tag}`, () => {
      if (register_script_font(bytes, tag)) deferStash.scripts.delete(tag);
    });
  }
  return true;
}

export function startFontPrefetch(scan?: SourceFontScan): void {
  if (deferStarted) return;
  deferStarted = true;
  decideFontMode(scan);
  noteScan(scan);
  const wants = computeFontWants(scan);
  deferWants = wants;
  const all: Promise<void>[] = [];
  const kick = (
    fetchPromise: Promise<Uint8Array>,
    storeBytes: (bytes: Uint8Array) => void,
    tier: "core" | "optional" | "extra",
    label: string,
  ): void => {
    all.push(
      fetchPromise
        .then((bytes) => {
          storeBytes(bytes);
          if (deferDemandArmed) tryRegisterDeferred();
        })
        .catch((error) => {
          if (tier === "core") deferCoreFailed = true;
          if (tier === "optional") {
            deferSettledEmpty.add(label);
            if (deferDemandArmed) tryRegisterDeferred();
          }
          console.warn(`[kitesurf-fonts] deferred ${label} fetch failed:`, String(error));
        }),
    );
  };
  deferCorePaths = uaFacePaths(wants.serif);
  deferStash.core = deferCorePaths.map(() => null);
  deferCorePaths.forEach((path, i) => {
    if (!path) return;
    kick(
      fetchFaceBytes(path),
      (bytes) => (deferStash.core[i] = bytes),
      i < REQUIRED_UA_FACES ? "core" : "optional",
      path,
    );
  });
  if (wants.mono) {
    kick(fetchFaceBytes(MONO_FONT_PATH), (bytes) => (deferStash.mono = bytes), "optional", "mono");
  }
  if (wants.symbols) {
    kick(
      fetchFaceBytes(SYMBOL_FONT_PATHS[0]),
      (bytes) => (deferStash.symbols = bytes),
      "extra",
      "symbols",
    );
  }
  if (wants.symbols2) {
    kick(
      fetchFaceBytes(SYMBOL_FONT_PATHS[1]),
      (bytes) => (deferStash.symbols2 = bytes),
      "extra",
      "symbols2",
    );
  }
  if (wants.math) {
    kick(fetchFaceBytes(MATH_FONT_PATH), (bytes) => (deferStash.math = bytes), "extra", "math");
  }
  if (wants.emoji) {
    kick(
      fetchBytes(EMOJI_SHAPING_PATH).catch(() => fetchBytes(EMOJI_FONT_PATH)),
      (bytes) => (deferStash.emoji = bytes),
      "extra",
      "emoji",
    );
  }
  if (wants.cjk) {
    kick(
      fetchFaceBytes(CJK_FONT_PATH, CJK_SHAPING_PATH),
      (bytes) => (deferStash.cjk = bytes),
      "extra",
      "cjk",
    );
  }
  for (const font of wants.cjkRegions) {
    kick(
      fetchFaceBytes(font.path, font.shapingPath),
      (bytes) => deferStash.cjkRegions.set(font.region, bytes),
      "extra",
      `cjk:${font.region}`,
    );
  }
  for (const scriptFont of wants.scripts) {
    kick(
      fetchFaceBytes(scriptFont.path),
      (bytes) => deferStash.scripts.set(scriptFont.tag, bytes),
      "extra",
      scriptFont.tag,
    );
  }
  deferFetchSettled = Promise.all(all).then(() => undefined);
  console.log(
    `[kitesurf-fonts] deferred: prefetching ${all.length} face file(s), registration on demand`,
  );
}

let parkedFontReleaseHook: (() => void) | null = null;

export function setParkedFontReleaseHook(cb: () => void): void {
  parkedFontReleaseHook = cb;
}

export function fontDemandFired(): boolean {
  return deferDemandArmed;
}

function releaseParkedFonts(): void {
  try {
    parkedFontReleaseHook?.();
  } catch (e) {
    console.warn("[kitesurf-fonts] parked font release failed:", String(e));
  }
}

export function demandDeferredFonts(): boolean {
  if (!deferStarted) {
    releaseParkedFonts();
    return true;
  }
  deferDemandArmed = true;
  releaseParkedFonts();
  if (deferCoreRegistered) {
    tryRegisterDeferred();
    return true;
  }
  if (tryRegisterDeferred()) return true;
  deferDegradedReads++;
  if (deferDegradedReads === 1) {
    console.warn(
      "[kitesurf-fonts] layout demand before deferred font bytes arrived — degraded read",
    );
  }
  return false;
}

export async function awaitDeferredFontBytes(): Promise<void> {
  if (!deferStarted || deferFetchSettled === null) return;
  await deferFetchSettled;
}

export async function awaitDeferredFonts(): Promise<void> {
  if (!deferStarted) return;
  deferDemandArmed = true;
  releaseParkedFonts();
  if (deferFetchSettled) await deferFetchSettled;
  tryRegisterDeferred();
}

export function fontDeferActive(): boolean {
  return startupFontDefer === true && startupPixelFree === true;
}
