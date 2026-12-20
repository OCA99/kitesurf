// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Queues Canvas 2D operations in JavaScript and flushes them to wasm-backed canvas surfaces.

import type * as Idl from "./idl/types.generated.js";
import { SVG_NS } from "./constants.js";
import { ksGlobal, ksGlobalByKey, dom, getDocumentUrl } from "./state.js";
import { getInternalState } from "./internal-state.js";
import { canvas2dCache, postMutationHooks } from "./registries.js";
import { DOMRectReadOnly } from "./element/rect.js";
import { markBrandWrapped } from "./webidl.js";
import { ksInternals } from "./internals.js";
import { errorMessage } from "./util/strings.js";

// Origin checks must not read URL intrinsics after page code can replace them.
const CanvasURL = URL;
const canvasUrlGetter = (name: "href" | "origin" | "protocol"): ((this: URL) => string) => {
  const getter = Object.getOwnPropertyDescriptor(CanvasURL.prototype, name)?.get;
  if (typeof getter !== "function") throw new Error(`URL ${name} getter unavailable`);
  return getter;
};
const canvasUrlHref = canvasUrlGetter("href");
const canvasUrlOrigin = canvasUrlGetter("origin");
const canvasUrlProtocol = canvasUrlGetter("protocol");

// The taint decision parses page-written attribute text, so it must not call a
// String member the page can replace: a replaced `String` or `toLowerCase` can
// otherwise turn a cross-origin candidate into a same-origin one.
const nativeApply = Reflect.apply;
const nativeCall = Function.prototype.call;
const nativeBind = Function.prototype.bind;
// `bind.call(bind, call)` with all three intrinsics captured at module load: the
// result invokes a method with its first argument as `this` and allocates no
// argument list, so later page replacements cannot intercept the call.
const uncurriedBinder = nativeApply(nativeBind, nativeBind, [nativeCall]) as (
  fn: unknown,
) => unknown;
function bindMethod<T>(fn: unknown): T {
  return uncurriedBinder(fn) as T;
}
const CanvasString = String;
const stringToLowerCase = bindMethod<(s: string) => string>(String.prototype.toLowerCase);
const stringCharCodeAt = bindMethod<(s: string, i: number) => number>(String.prototype.charCodeAt);
const stringSlice = bindMethod<(s: string, a: number, b: number) => string>(String.prototype.slice);
const regexpTest = bindMethod<(re: RegExp, s: string) => boolean>(RegExp.prototype.test);
const urlHref = bindMethod<(url: URL) => string>(canvasUrlHref);
const urlOrigin = bindMethod<(url: URL) => string>(canvasUrlOrigin);
const urlProtocol = bindMethod<(url: URL) => string>(canvasUrlProtocol);

// Captured at shim init: page code shares this realm and can replace
// globalThis.DOMException with a class that drops the name, which would make a
// taint check throw something its caller does not recognise as a SecurityError.
const CanvasDOMException = ksGlobal.DOMException;

class PinnedRef<T extends object> {
  private _v: T;
  constructor(v: T) {
    this._v = v;
  }
  deref(): T {
    return this._v;
  }
}
const CtxWeakRef: new <T extends object>(v: T) => { deref(): T | undefined } =
  ksGlobal.WeakRef ?? PinnedRef;

const detachedDirty = new Set<{ deref(): CanvasHost | undefined }>();
postMutationHooks.push(() => {
  if (detachedDirty.size === 0) return;
  for (const ref of [...detachedDirty]) {
    const c = ref.deref();
    if (!c) {
      detachedDirty.delete(ref);
      continue;
    }
    if (!c.isConnected) continue;
    detachedDirty.delete(ref);
    try {
      c.__ks2dCtx?.__ksConnectedPush?.();
    } catch {}
  }
});

const PUSH_MIN_INTERVAL_MS = 66;

function pushMinIntervalMs(): number {
  const v = Number(ksInternals.canvasPushMs) | 0;
  return v > 0 ? v : PUSH_MIN_INTERVAL_MS;
}

const OP_QUEUE_HIGH_WATER = 8192;
const OP_QUEUE_FONT_HOLD_LIMIT_FACTOR = 4;

let fontHold: Promise<void> | null = null;
const heldPushes: Set<() => void> = new Set();

function noteOutlineDemand(): void {
  if (fontHold) return;
  let p: Promise<void> | null | undefined = null;
  try {
    p = ksInternals.demandFontOutlines?.();
  } catch {}
  if (p && typeof p.then === "function") {
    fontHold = p;
    const release = () => {
      fontHold = null;
      const retries = [...heldPushes];
      heldPushes.clear();
      for (const fn of retries) {
        try {
          fn();
        } catch {}
      }
    };
    p.then(release, release);
  }
}

// Mirrors page-script's NON_LATIN_SVG: codepoints outside the UA faces' guaranteed
// Latin, Greek/Cyrillic, punctuation and currency coverage need full outlines.
const NON_LATIN_TEXT = /[\u0530-\u1DFF\u1F00-\u1FFF\u2070-\u209F\u20D0-\u{10FFFF}]/u;

function batchHasTextOp(ops: CanvasOp[]): boolean {
  for (let i = 0; i < ops.length; i++) {
    const op = ops[i];
    if (op && (op.o === "fillText" || op.o === "strokeText")) return true;
  }
  return false;
}

function textNeedsNonLatinOutlines(text: string): boolean {
  return regexpTest(NON_LATIN_TEXT, text);
}

function firstNonLatinTextOpIndex(ops: CanvasOp[]): number {
  for (let i = 0; i < ops.length; i++) {
    const op = ops[i];
    if (!op || (op.o !== "fillText" && op.o !== "strokeText")) continue;
    const text = op.s;
    if (typeof text === "string" && textNeedsNonLatinOutlines(text)) return i;
  }
  return -1;
}

function bumpPaintNeutral(nodeId?: number): void {
  try {
    const cs = getInternalState();
    cs.mutationSeq = (cs.mutationSeq | 0) + 1;
    cs.lastMutationAt = Date.now();
    cs.paintNeutralSeq = (cs.paintNeutralSeq | 0) + 1;
    if (typeof nodeId === "number" && nodeId >= 0 && cs.damageNodes) {
      cs.damageNodes.add(nodeId | 0);
    }
  } catch {}
}

const MAX_IMAGE_DATA_PIXELS = 4096 * 4096;

// The renderer clamps a canvas surface to 4096 per axis, so a pattern copy
// larger than that would be truncated. Those sources keep sampling live.
const MAX_PATTERN_SNAPSHOT_DIM = 4096;

// What the context hands back: the page's ImageData, or this record where
// the global is missing. Float16 pixel data is a half-float per component
// instead of a byte, so the array type is the union of both representations.
type ImageDataLike = {
  readonly width: number;
  readonly height: number;
  readonly data: Uint8ClampedArray | Float16Pixels;
  readonly colorSpace?: string;
};

// The half-float view of an `rgba-float16` ImageData: one 0..1 component per
// entry, four per pixel.
type Float16Pixels = { readonly length: number; [index: number]: number };

type TextMetricsLike = {
  width: number;
  actualBoundingBoxLeft: number;
  actualBoundingBoxRight: number;
  actualBoundingBoxAscent: number;
  actualBoundingBoxDescent: number;
  fontBoundingBoxAscent: number;
  fontBoundingBoxDescent: number;
  emHeightAscent: number;
  emHeightDescent: number;
  hangingBaseline: number;
  ideographicBaseline: number;
  alphabeticBaseline: number;
};

// One shaped cluster as the renderer reports it: UTF-16 text range, pen
// position and advance in text space, and the glyph ink box. `x`/`width`
// include the letter and word spacing that follows the cluster.
type EngineTextCluster = {
  start: number;
  end: number;
  x: number;
  width: number;
  inkLeft: number;
  inkRight: number;
  inkAscent: number;
  inkDescent: number;
  ink: boolean;
  rtl: boolean;
};

type TextClusterLike = {
  x: number;
  y: number;
  start: number;
  end: number;
  align: string;
  baseline: string;
};

type TextClusterOptions = {
  align?: string;
  baseline?: string;
  x?: number;
  y?: number;
};

// The context state at measure time, plus the renderer's cluster table. The
// range methods only read this table: a query never re-shapes the text.
type TextMetricsData = {
  text: string;
  // The context's raw `textAlign` is what a cluster reports; the resolved
  // left/right/center value is what positions it against the text origin.
  align: string;
  resolvedAlign: "left" | "right" | "center";
  baseline: string;
  direction: "ltr" | "rtl";
  width: number;
  ascent: number;
  descent: number;
  hanging: number;
  ideographic: number;
  inkDelta: number;
  clusters: EngineTextCluster[];
};

const textMetricsData = new WeakMap<object, TextMetricsData>();
const clusterState = new WeakMap<
  object,
  {
    metrics: TextMetricsImpl;
    cluster: EngineTextCluster;
    x: number;
    y: number;
    align: string;
    baseline: string;
  }
>();

function clusterNumber(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

// The engine's per-baseline offset from the alphabetic baseline, with y up:
// `top` sits at the ascent, `bottom` at minus the descent. These are the same
// values the renderer uses to place text, so cluster y matches drawn pixels.
function fontBaselineOffset(baseline: string, d: TextMetricsData): number {
  switch (baseline) {
    case "top":
      return d.ascent;
    case "hanging":
      return d.hanging;
    case "middle":
      return (d.ascent - d.descent) / 2;
    case "bottom":
      return -d.descent;
    case "ideographic":
      return d.ideographic;
    default:
      return 0;
  }
}

// The positive distance from the text's left edge to the alignment anchor.
function alignOffset(width: number, align: string, direction: "ltr" | "rtl"): number {
  switch (align) {
    case "right":
      return width;
    case "center":
      return width / 2;
    case "left":
      return 0;
    case "start":
      return direction === "rtl" ? width : 0;
    case "end":
      return direction === "rtl" ? 0 : width;
    default:
      return 0;
  }
}

// The renderer's align shift is the offset from the anchor back to the text's
// left edge, so it is the negated anchor offset.
function alignShift(width: number, align: "left" | "right" | "center"): number {
  switch (align) {
    case "right":
      return -width;
    case "center":
      return -width / 2;
    default:
      return 0;
  }
}

// `[EnforceRange] unsigned long`: negative and non-finite inputs are a
// TypeError, not the silent wrap a plain WebIDL conversion would produce.
function unsignedIndex(value: unknown, name: string): number {
  if (typeof value === "bigint") throw new TypeError(`${name} must be a number`);
  const n = Number(value);
  if (!Number.isFinite(n) || n < 0) {
    throw new TypeError(`${name} must be a non-negative integer`);
  }
  return Math.trunc(n);
}

function checkRange(start: number, end: number, length: number, allowReversed: boolean): void {
  if (start > length || end > length) throw domExc("index out of range", "IndexSizeError");
  if (!allowReversed && start > end) {
    throw domExc("start is after end", "IndexSizeError");
  }
}

// The x coordinate of a text index in visual order, used for the zero-width
// rectangle of a reversed selection range.
function indexPosition(clusters: EngineTextCluster[], index: number): number {
  for (const cluster of clusters) {
    if (index >= cluster.start && index < cluster.end) {
      const length = cluster.end - cluster.start;
      return cluster.x + (length > 0 ? (cluster.width * (index - cluster.start)) / length : 0);
    }
  }
  if (clusters.length > 0 && index >= clusters[clusters.length - 1].end) {
    const last = clusters[clusters.length - 1];
    return last.x + last.width;
  }
  return 0;
}

class TextMetricsImpl {
  width = 0;
  actualBoundingBoxLeft = 0;
  actualBoundingBoxRight = 0;
  actualBoundingBoxAscent = 0;
  actualBoundingBoxDescent = 0;
  fontBoundingBoxAscent = 0;
  fontBoundingBoxDescent = 0;
  emHeightAscent = 0;
  emHeightDescent = 0;
  hangingBaseline = 0;
  ideographicBaseline = 0;
  alphabeticBaseline = 0;

  constructor(metrics: TextMetricsLike, data: TextMetricsData) {
    this.width = metrics.width;
    this.actualBoundingBoxLeft = metrics.actualBoundingBoxLeft;
    this.actualBoundingBoxRight = metrics.actualBoundingBoxRight;
    this.actualBoundingBoxAscent = metrics.actualBoundingBoxAscent;
    this.actualBoundingBoxDescent = metrics.actualBoundingBoxDescent;
    this.fontBoundingBoxAscent = metrics.fontBoundingBoxAscent;
    this.fontBoundingBoxDescent = metrics.fontBoundingBoxDescent;
    this.emHeightAscent = metrics.emHeightAscent;
    this.emHeightDescent = metrics.emHeightDescent;
    this.hangingBaseline = metrics.hangingBaseline;
    this.ideographicBaseline = metrics.ideographicBaseline;
    this.alphabeticBaseline = metrics.alphabeticBaseline;
    textMetricsData.set(this, data);
  }

  getTextClusters(
    startOrOptions?: number | TextClusterOptions,
    end?: number,
    options?: TextClusterOptions,
  ): TextClusterLike[] {
    const d = textMetricsData.get(this);
    if (!d) return [];
    let start = 0;
    let stop = d.text.length;
    let opts = options;
    if (startOrOptions === null) {
      opts = {};
    } else if (typeof startOrOptions === "object") {
      opts = startOrOptions;
    } else if (startOrOptions !== undefined) {
      start = unsignedIndex(startOrOptions, "start");
      stop = unsignedIndex(end, "end");
      checkRange(start, stop, d.text.length, false);
    }
    const align = opts && typeof opts.align === "string" ? opts.align : d.align;
    const baseline = opts && typeof opts.baseline === "string" ? opts.baseline : d.baseline;
    const contextAlign = alignOffset(d.width, d.resolvedAlign, d.direction);
    const y = fontBaselineOffset(d.baseline, d) - fontBaselineOffset(baseline, d);
    const out: TextClusterLike[] = [];
    for (const cluster of d.clusters) {
      if (cluster.end <= start || cluster.start >= stop) continue;
      const x = cluster.x + alignOffset(cluster.width, align, d.direction) - contextAlign;
      const value: TextClusterLike = {
        x,
        y,
        start: cluster.start,
        end: cluster.end,
        align,
        baseline,
      };
      clusterState.set(value, { metrics: this, cluster, x, y, align, baseline });
      out.push(value);
    }
    return out;
  }

  getIndexFromOffset(offset: number): number {
    const d = textMetricsData.get(this);
    if (!d) return 0;
    const value = Number(offset);
    if (!Number.isFinite(value)) return 0;
    const position = value + alignOffset(d.width, d.resolvedAlign, d.direction);
    const visual = d.clusters.slice().sort((a, b) => a.x - b.x);
    let count = 0;
    for (const cluster of visual) {
      if (position < cluster.x) break;
      const inside =
        position < cluster.x + cluster.width || (cluster.width === 0 && position === cluster.x);
      if (inside) {
        if (position > cluster.x + cluster.width / 2) {
          count += cluster.end - cluster.start;
        }
        return d.direction === "rtl" ? d.text.length - count : count;
      }
      count += cluster.end - cluster.start;
    }
    return d.direction === "rtl" ? d.text.length - count : count;
  }

  getSelectionRects(start: number, end: number): DOMRectReadOnly[] {
    const d = textMetricsData.get(this);
    if (!d) return [];
    const from = unsignedIndex(start, "start");
    const to = unsignedIndex(end, "end");
    checkRange(from, to, d.text.length, true);
    const top = -d.ascent;
    const height = d.ascent + d.descent;
    const contextAlign = alignOffset(d.width, d.resolvedAlign, d.direction);
    const visual = d.clusters.slice().sort((a, b) => a.x - b.x);
    if (from > to) {
      return [new DOMRectReadOnly(indexPosition(visual, from) - contextAlign, top, 0, height)];
    }
    if (from === to) return [];
    const rects: DOMRectReadOnly[] = [];
    let run: { x0: number; x1: number; rtl: boolean } | null = null;
    for (const cluster of visual) {
      if (cluster.end <= from || cluster.start >= to) continue;
      const length = cluster.end - cluster.start;
      const charWidth = length > 0 ? cluster.width / length : 0;
      const localStart = Math.max(from, cluster.start) - cluster.start;
      const localEnd = Math.min(to, cluster.end) - cluster.start;
      const x0 = cluster.x + charWidth * localStart - contextAlign;
      const x1 = cluster.x + charWidth * localEnd - contextAlign;
      if (run && run.rtl === cluster.rtl && Math.abs(run.x1 - x0) < 0.5) {
        run.x1 = x1;
      } else {
        if (run) rects.push(new DOMRectReadOnly(run.x0, top, run.x1 - run.x0, height));
        run = { x0, x1, rtl: cluster.rtl };
      }
    }
    if (run) rects.push(new DOMRectReadOnly(run.x0, top, run.x1 - run.x0, height));
    return rects;
  }

  getActualBoundingBox(start: number, end: number): DOMRectReadOnly {
    const d = textMetricsData.get(this);
    if (!d) return new DOMRectReadOnly();
    const from = unsignedIndex(start, "start");
    const to = unsignedIndex(end, "end");
    checkRange(from, to, d.text.length, false);
    const shift = alignShift(d.width, d.resolvedAlign);
    let minX = Infinity;
    let maxX = -Infinity;
    let ascent = 0;
    let descent = 0;
    let found = false;
    for (const cluster of d.clusters) {
      if (cluster.end <= from || cluster.start >= to || !cluster.ink) continue;
      minX = Math.min(minX, cluster.inkLeft);
      maxX = Math.max(maxX, cluster.inkRight);
      ascent = Math.max(ascent, cluster.inkAscent);
      descent = Math.max(descent, cluster.inkDescent);
      found = true;
    }
    if (!found) {
      const left = -shift;
      const right = d.width + shift;
      return new DOMRectReadOnly(-left, -d.ascent, left + right, d.ascent + d.descent);
    }
    const left = -minX - shift;
    const right = maxX + d.inkDelta + shift;
    return new DOMRectReadOnly(-left, -ascent, left + right, ascent + descent);
  }
}

function parseEngineClusters(raw: unknown): EngineTextCluster[] {
  if (!Array.isArray(raw)) return [];
  const out: EngineTextCluster[] = [];
  for (const value of raw) {
    if (!isRecord(value)) continue;
    const start = Number(Reflect.get(value, "start"));
    const end = Number(Reflect.get(value, "end"));
    const x = Number(Reflect.get(value, "x"));
    const width = Number(Reflect.get(value, "width"));
    if (![start, end, x, width].every(Number.isFinite)) continue;
    out.push({
      start,
      end,
      x,
      width,
      inkLeft: clusterNumber(Reflect.get(value, "inkLeft")),
      inkRight: clusterNumber(Reflect.get(value, "inkRight")),
      inkAscent: clusterNumber(Reflect.get(value, "inkAscent")),
      inkDescent: clusterNumber(Reflect.get(value, "inkDescent")),
      ink: Reflect.get(value, "ink") === true,
      rtl: Reflect.get(value, "rtl") === true,
    });
  }
  return out;
}

// WebIDL `long` conversion for canvas coordinates: non-finite values and
// BigInts are TypeErrors rather than silent zeros.
function checkedLong(value: unknown, name: string): number {
  if (typeof value === "bigint") throw new TypeError(`${name} must be a number`);
  const n = Number(value);
  if (!Number.isFinite(n)) throw new TypeError(`${name} must be finite`);
  return n | 0;
}

// WebIDL `unrestricted double` conversion: BigInt is a TypeError rather than
// the silent 0 that Number(0n) would produce. Non-numeric values become NaN and
// the caller decides whether that is ignored.
function unrestrictedDouble(value: unknown): number {
  if (typeof value === "bigint") throw new TypeError("expected a number");
  return Number(value);
}

function isImageDataValue(
  value: unknown,
): value is { width: number; height: number; data: unknown } {
  if (typeof value !== "object" || value === null) return false;
  const ID = ksGlobal.ImageData;
  if (typeof ID === "function" && value instanceof ID) return true;
  // structuredClone drops the page ImageData prototype while keeping its typed-array data
  // and colorSpace; reject plain records like { width, height, data: [255, ...] }.
  if (typeof Reflect.get(value, "colorSpace") !== "string") return false;
  const width = Reflect.get(value, "width");
  const height = Reflect.get(value, "height");
  if (
    typeof width !== "number" ||
    typeof height !== "number" ||
    !Number.isInteger(width) ||
    !Number.isInteger(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return false;
  }
  const data = Reflect.get(value, "data");
  if (!ArrayBuffer.isView(data) || data instanceof DataView) return false;
  return Reflect.get(data, "length") === width * height * 4;
}

function makeImageData(width: number, height: number, data?: Uint8ClampedArray): ImageDataLike {
  if (width * height > MAX_IMAGE_DATA_PIXELS) {
    throw new RangeError("ImageData size exceeds the supported range");
  }
  const bytes = data ?? new Uint8ClampedArray(width * height * 4);
  const ID = ksGlobal.ImageData;
  if (typeof ID === "function") {
    try {
      return new ID(bytes, width, height);
    } catch {}
  }
  return { width, height, data: bytes, colorSpace: "srgb" };
}

// `rgba-float16` data is not a byte array, so it is identified by shape: an
// indexable object with a length that is not a Uint8ClampedArray.
function isFloat16Pixels(value: unknown): value is Float16Pixels {
  return (
    typeof value === "object" &&
    value !== null &&
    !(value instanceof Uint8ClampedArray) &&
    typeof Reflect.get(value, "length") === "number"
  );
}

function imageDataPixelFormat(settings: unknown): "rgba-unorm8" | "rgba-float16" {
  if (!isRecord(settings)) return "rgba-unorm8";
  return Reflect.get(settings, "pixelFormat") === "rgba-float16" ? "rgba-float16" : "rgba-unorm8";
}

// The page's ImageData constructor allocates the half-float array; the record
// is only kept when it really reports one, so an unsupported Float16Array
// falls back to the unorm8 representation instead of throwing.
function makeFloat16ImageData(width: number, height: number): ImageDataLike | null {
  const ID = ksGlobal.ImageData;
  if (typeof ID !== "function") return null;
  try {
    const created: unknown = Reflect.construct(ID, [
      width,
      height,
      { pixelFormat: "rgba-float16" },
    ]);
    if (
      isRecord(created) &&
      typeof Reflect.get(created, "width") === "number" &&
      typeof Reflect.get(created, "height") === "number" &&
      isFloat16Pixels(Reflect.get(created, "data"))
    ) {
      return created as ImageDataLike;
    }
  } catch {}
  return null;
}

// ImageData components as unorm8 bytes. Float16 components are 0..1, and a
// Uint8ClampedArray assignment clamps and rounds them to the surface range.
function imageDataBytes(image: {
  width: number;
  height: number;
  data: unknown;
}): Uint8ClampedArray {
  const data = image.data;
  if (data instanceof Uint8ClampedArray) return data;
  const bytes = new Uint8ClampedArray(image.width * image.height * 4);
  if (isFloat16Pixels(data)) {
    const count = Math.min(bytes.length, data.length);
    for (let i = 0; i < count; i++) bytes[i] = data[i] * 255;
  }
  return bytes;
}

// The canvas spec converts ImageData dimensions to `long` (truncate toward
// zero), takes the magnitude, and rejects non-finite values with a TypeError
// before the zero-size IndexSizeError check.
function imageDataDimension(value: unknown): number {
  if (typeof value === "bigint") throw new TypeError("ImageData dimensions must be numbers");
  const n = Number(value);
  if (!Number.isFinite(n)) throw new TypeError("ImageData dimensions must be finite");
  return Math.abs(Math.trunc(n));
}

function domExc(message: string, name: string): Error {
  try {
    return new CanvasDOMException(message, name);
  } catch {
    return Object.assign(new Error(message), { name });
  }
}

function serializeColor(v: unknown): string {
  try {
    return dom.canvasSerializeColor(String(v));
  } catch {
    return "";
  }
}

// fillStyle also accepts CSS Color objects ({r, g, b, a} in 0..1) and CSS
// Typed OM color values. The renderer takes CSS text, so both are serialized
// through it and stored as the canonical string the getter reports.
function plainColorObjectCss(v: object): string | null {
  const r = Reflect.get(v, "r");
  const g = Reflect.get(v, "g");
  const b = Reflect.get(v, "b");
  if (typeof r !== "number" || typeof g !== "number" || typeof b !== "number") return null;
  const to8 = (n: number): number => Math.round(Math.min(1, Math.max(0, n)) * 255);
  const rawAlpha = Reflect.get(v, "a");
  const alpha = typeof rawAlpha === "number" ? Math.min(1, Math.max(0, rawAlpha)) : 1;
  if (alpha >= 1) return `rgb(${to8(r)}, ${to8(g)}, ${to8(b)})`;
  return `rgba(${to8(r)}, ${to8(g)}, ${to8(b)}, ${alpha})`;
}

function isCurrentColorKeyword(text: string): boolean {
  return stringToLowerCase(text.trim()) === "currentcolor";
}

function currentColorCss(canvas: object | null): string | null {
  // A canvas outside a document, and a gradient stop with no element context,
  // resolve currentColor to opaque black.
  if (!canvas || !Reflect.get(canvas, "isConnected")) return "#000000";
  try {
    const gcs = ksGlobal.getComputedStyle;
    if (typeof gcs === "function") {
      const computed = Reflect.get(gcs(canvas), "color");
      if (typeof computed === "string" && computed) return serializeColor(computed) || null;
    }
  } catch {}
  return null;
}

// The canvas element's computed font size is the reference for `%` and `em`
// font sizes. A detached or unreadable element uses the canvas default of 10px.
function canvasFontSizePx(canvas: object | null): number {
  if (!canvas || !Reflect.get(canvas, "isConnected")) return 10;
  try {
    const gcs = ksGlobal.getComputedStyle;
    if (typeof gcs === "function") {
      const fontSize = Reflect.get(gcs(canvas), "fontSize");
      if (typeof fontSize === "string") {
        const px = Number.parseFloat(fontSize);
        if (Number.isFinite(px) && px > 0) return px;
      }
    }
  } catch {}
  return 10;
}

// The canvas element's computed line-height is the reference for `lh` font
// sizes. `normal` has no length, so it falls back to the element's font size.
function canvasLineHeightPx(canvas: object | null): number {
  if (!canvas || !Reflect.get(canvas, "isConnected")) return canvasFontSizePx(canvas);
  try {
    const gcs = ksGlobal.getComputedStyle;
    if (typeof gcs === "function") {
      const lineHeight = Reflect.get(gcs(canvas), "lineHeight");
      if (typeof lineHeight === "string") {
        const px = Number.parseFloat(lineHeight);
        if (Number.isFinite(px) && px > 0) return px;
      }
    }
  } catch {}
  return canvasFontSizePx(canvas);
}

// Replace a `currentcolor` token inside a colour expression (`color-mix()`,
// relative `rgb(from currentcolor ...)`) with the canvas element's computed
// colour before the renderer parses it. Plain `currentcolor` is handled by the
// caller; this only rewrites the keyword when it is embedded in another color.
function substituteCurrentColor(text: string, canvas: object | null): string {
  if (!/currentcolor/i.test(text)) return text;
  const current = currentColorCss(canvas);
  if (!current) return text;
  return text.replace(/currentcolor/gi, current);
}

function styleColorCss(v: unknown, canvas: object | null): string | null {
  // `currentcolor` resolves against the canvas element's computed color before
  // serialization. The keyword check runs first: serializing it would fail and
  // the assignment would silently keep the previous style.
  if (typeof v === "string") {
    if (isCurrentColorKeyword(v)) return currentColorCss(canvas) || serializeColor(v) || null;
    return serializeColor(substituteCurrentColor(v, canvas)) || null;
  }
  if (typeof v !== "object" || v === null) return null;
  const plain = plainColorObjectCss(v);
  if (plain !== null) return serializeColor(plain) || null;
  // A throwing toString() is the caller's TypeError, not an invalid color.
  const text = String(v);
  if (isCurrentColorKeyword(text)) return currentColorCss(canvas) || serializeColor(text) || null;
  return serializeColor(substituteCurrentColor(text, canvas)) || null;
}

type CanvasGradientSpec = {
  k: "linear" | "radial" | "conic";
  v: number[];
  stops: Array<[number, string]>;
};

type CanvasPatternSpec = {
  k: "pattern";
  id: number;
  rep: string;
  oc?: boolean;
};

type CanvasStyleSpec = { k: "color"; c: string } | CanvasGradientSpec | CanvasPatternSpec;

type CanvasOp = {
  o: string;
  a?: number[];
  s?: string;
  g?: CanvasStyleSpec;
  id?: number;
  oc?: boolean;
  // Intrinsic size of a canvas source, so a context-less canvas can still be
  // drawn as the transparent black bitmap it represents.
  sw?: number;
  sh?: number;
  // A gradient style queued by reference: its stops are read at flush time, so
  // addColorStop() after the assignment still affects the next draw.
  grad?: CanvasGradientShim;
};

type CanvasImageSource =
  | { id: number; kind: "canvas" }
  | { id: number; kind: "img"; oc: boolean; src: string }
  | { id: number; kind: "svgimage" };

// Captured before page script runs, which can replace JSON.stringify or add toJSON, push or
// iterator methods to a prototype. Serialization walks these private copies, so a page hook
// never receives a queued operation.
const stringifyBatch = JSON.stringify;
const ownKeys = Object.keys;
const ownDescriptor = Object.getOwnPropertyDescriptor;
const createObject = Object.create;
const setPrototype = Object.setPrototypeOf;
const defineProperty = Object.defineProperty;
const isArray = Array.isArray;
const MAX_BATCH_DEPTH = 32;

function snapshotBatchValue(value: unknown, depth = 0): unknown {
  if (value === null || typeof value !== "object") return value;
  if (depth > MAX_BATCH_DEPTH) throw new TypeError("canvas operation is too deep");
  // Both copies have a null prototype, so plain assignment cannot reach a page
  // setter on Object.prototype or Array.prototype.
  const copy = (isArray(value) ? setPrototype([], null) : createObject(null)) as Record<
    string,
    unknown
  >;
  const keys = ownKeys(value);
  for (let i = 0; i < keys.length; i++) {
    const key = keys[i];
    const descriptor = ownDescriptor(value, key);
    if (!descriptor || !("value" in descriptor)) {
      throw new TypeError("canvas operation contains an accessor");
    }
    // A function value could only be a page-installed hook such as toJSON.
    if (typeof descriptor.value === "function") continue;
    copy[key] = snapshotBatchValue(descriptor.value, depth + 1);
  }
  return copy;
}

// Sets a flag as an own data property, so an Object.prototype setter for the
// name cannot receive the operation or swallow the flag.
function defineFlag<T extends object>(target: T, name: string, value: boolean): T {
  defineProperty(target, name, {
    value,
    enumerable: true,
    configurable: true,
    writable: true,
  });
  return target;
}

// Appends without Array.prototype.push, which a page can replace and observe the private array.
function appendPrivate<T>(array: T[], value: T): void {
  defineProperty(array, array.length, {
    value,
    enumerable: true,
    configurable: true,
    writable: true,
  });
}

// Keep operation metadata private so page properties cannot forge renderer input.
const gradientSpecs = new WeakMap<object, CanvasGradientSpec>();
const gradientGet = gradientSpecs.get.bind(gradientSpecs);
const gradientSet = gradientSpecs.set.bind(gradientSpecs);
const patternSpecs = new WeakMap<object, CanvasPatternSpec>();
const patternGet = patternSpecs.get.bind(patternSpecs);
const patternSet = patternSpecs.set.bind(patternSpecs);
// A pattern's pixel snapshot is a hidden canvas. Retaining it through the
// pattern keeps the surface registry from dropping the pixels the spec id
// points at once the element is otherwise unreachable.
const patternSnapshots = new WeakMap<object, object>();

// A gradient style op carries the gradient object until the batch is flushed.
function resolveGradientOp(op: CanvasOp): CanvasOp {
  const grad = op.grad;
  if (!grad) return op;
  const spec = gradientGet(grad);
  const out: CanvasOp = { o: op.o };
  if (spec) {
    const stops: CanvasGradientSpec["stops"] = [];
    for (let i = 0; i < spec.stops.length; i++) appendPrivate(stops, spec.stops[i]);
    out.g = { ...spec, stops };
  }
  return out;
}

// Neither interface has a constructor; the context passes this.
const CANVAS_STYLE_TOKEN = Symbol("kitesurfCanvasStyle");

export class CanvasGradientShim implements Idl.CanvasGradient {
  constructor(token: symbol, spec: CanvasGradientSpec) {
    if (token !== CANVAS_STYLE_TOKEN) throw new TypeError("Illegal constructor");
    gradientSet(this, spec);
  }
  addColorStop(offset: number, color: string): void {
    const off = Number(offset);
    if (!Number.isFinite(off)) throw new TypeError("offset must be finite");
    if (!(off >= 0 && off <= 1)) {
      throw domExc("offset out of range", "IndexSizeError");
    }
    // A gradient stop has no element to resolve currentColor against, so the
    // keyword resolves to opaque black.
    const css = styleColorCss(String(color), null);
    if (!css) throw domExc("invalid color", "SyntaxError");
    const spec = gradientGet(this);
    if (!spec) throw new TypeError("Illegal invocation");
    appendPrivate(spec.stops, [off, css]);
  }
}

export class CanvasPatternShim implements Idl.CanvasPattern {
  constructor(token: symbol, spec: CanvasPatternSpec) {
    if (token !== CANVAS_STYLE_TOKEN) throw new TypeError("Illegal constructor");
    patternSet(this, spec);
  }
  setTransform(transform?: Idl.DOMMatrix2DInit): void {
    if (transform === undefined || transform === null) return;
    if (typeof transform !== "object") throw new TypeError("transform must be a DOMMatrix2DInit");
    // DOMMatrix2DInit carries both the short and long member names; supplying
    // both with different values is a TypeError, as the dictionary conversion
    // requires.
    const pairs: Array<[string, string]> = [
      ["a", "m11"],
      ["b", "m12"],
      ["c", "m21"],
      ["d", "m22"],
      ["e", "m41"],
      ["f", "m42"],
    ];
    for (let i = 0; i < pairs.length; i++) {
      const short = Reflect.get(transform, pairs[i][0]);
      const long = Reflect.get(transform, pairs[i][1]);
      if (short !== undefined && long !== undefined && Number(short) !== Number(long)) {
        throw new TypeError("conflicting matrix members");
      }
    }
    /* accepted, not applied */
  }
}

const LINE_CAPS = ["butt", "round", "square"];
const LINE_JOINS = ["miter", "round", "bevel"];
const TEXT_ALIGNS = ["start", "end", "left", "right", "center"];
const TEXT_BASELINES = ["alphabetic", "top", "hanging", "middle", "ideographic", "bottom"];
const COMPOSITES = [
  "source-over",
  "source-in",
  "source-out",
  "source-atop",
  "destination-over",
  "destination-in",
  "destination-out",
  "destination-atop",
  "lighter",
  "copy",
  "clear",
  "xor",
  "multiply",
  "screen",
  "overlay",
  "darken",
  "lighten",
  "color-dodge",
  "color-burn",
  "hard-light",
  "soft-light",
  "difference",
  "exclusion",
  "hue",
  "saturation",
  "color",
  "luminosity",
];

interface CanvasState {
  fillStyle: string | CanvasGradientShim | CanvasPatternShim;
  strokeStyle: string | CanvasGradientShim | CanvasPatternShim;
  globalAlpha: number;
  globalCompositeOperation: string;
  lineWidth: number;
  lineCap: string;
  lineJoin: string;
  miterLimit: number;
  lineDash: number[];
  lineDashOffset: number;
  shadowColor: string;
  shadowBlur: number;
  shadowOffsetX: number;
  shadowOffsetY: number;
  font: string;
  textAlign: string;
  textBaseline: string;
  imageSmoothingEnabled: boolean;
  imageSmoothingQuality: string;
  letterSpacing: string;
  wordSpacing: string;
  fontKerning: string;
  fontStretch: string;
  fontVariantCaps: string;
  textRendering: string;
  direction: string;
  lang: string;
  transform: number[];
}

function defaultState(): CanvasState {
  return {
    fillStyle: "#000000",
    strokeStyle: "#000000",
    globalAlpha: 1,
    globalCompositeOperation: "source-over",
    lineWidth: 1,
    lineCap: "butt",
    lineJoin: "miter",
    miterLimit: 10,
    lineDash: [] as number[],
    lineDashOffset: 0,
    shadowColor: "rgba(0, 0, 0, 0)",
    shadowBlur: 0,
    shadowOffsetX: 0,
    shadowOffsetY: 0,
    font: "10px sans-serif",
    textAlign: "start",
    textBaseline: "alphabetic",
    imageSmoothingEnabled: true,
    imageSmoothingQuality: "low",
    letterSpacing: "0px",
    wordSpacing: "0px",
    fontKerning: "auto",
    fontStretch: "normal",
    fontVariantCaps: "normal",
    textRendering: "auto",
    direction: "inherit",
    lang: "inherit",
    transform: [1, 0, 0, 1, 0, 0],
  };
}

const CSS_LENGTH_UNITS = [
  "px",
  "pt",
  "pc",
  "in",
  "cm",
  "mm",
  "q",
  "em",
  "rem",
  "ex",
  "ch",
  "cap",
  "ic",
  "lh",
  "rlh",
  "vw",
  "vh",
  "vmin",
  "vmax",
  "vb",
  "vi",
  "svw",
  "svh",
  "svi",
  "svb",
  "svmin",
  "svmax",
  "lvw",
  "lvh",
  "lvi",
  "lvb",
  "lvmin",
  "lvmax",
  "dvw",
  "dvh",
  "dvi",
  "dvb",
  "dvmin",
  "dvmax",
  "cqw",
  "cqh",
  "cqi",
  "cqb",
  "cqmin",
  "cqmax",
];

// Canonicalizes a CSS length: lowercase units, a normalized number, and a
// bare zero as 0px. Anything else is not a length the canvas accepts.
function normalizeCssLength(
  text: string,
  allowNegative: boolean,
  allowPercentage: boolean,
): string | null {
  const s = stringToLowerCase(text.trim());
  const m = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)([a-z%]+)$/.exec(s);
  if (!m) {
    return /^[+-]?(?:\d+\.?\d*|\.\d+)$/.test(s) && Number(s) === 0 ? "0px" : null;
  }
  const unit = m[2];
  if (unit === "%" ? !allowPercentage : CSS_LENGTH_UNITS.indexOf(unit) < 0) return null;
  const n = Number(m[1]);
  if (!Number.isFinite(n) || (!allowNegative && n < 0)) return null;
  return n + unit;
}

function parseCssSpacing(v: unknown, allowPercentage: boolean): string | null {
  return normalizeCssLength(String(v), true, allowPercentage);
}

const FONT_SIZE_KEYWORDS = [
  "xx-small",
  "x-small",
  "small",
  "medium",
  "large",
  "x-large",
  "xx-large",
  "xxx-large",
  "smaller",
  "larger",
];

const FONT_STYLES = ["italic", "oblique"];
const FONT_VARIANTS = ["small-caps"];
const FONT_STRETCHES = [
  "ultra-condensed",
  "extra-condensed",
  "condensed",
  "semi-condensed",
  "semi-expanded",
  "expanded",
  "extra-expanded",
  "ultra-expanded",
];
const GENERIC_FAMILIES = [
  "serif",
  "sans-serif",
  "cursive",
  "fantasy",
  "monospace",
  "system-ui",
  "ui-serif",
  "ui-sans-serif",
  "ui-monospace",
  "ui-rounded",
  "math",
  "emoji",
  "fangsong",
];
const CSS_WIDE_KEYWORDS = ["inherit", "initial", "unset", "revert", "revert-layer"];

function isFontWeight(token: string): boolean {
  if (token === "bold" || token === "bolder" || token === "lighter") return true;
  return /^\d{1,4}$/.test(token) && Number(token) >= 1 && Number(token) <= 1000;
}

// `%`, `em`, `lh` and `rlh` sizes are relative to the canvas element, so the
// stored value keeps the used pixel size. `lh`/`rlh` use the computed
// line-height the caller supplies; `rem` is not relative to the element and
// stays an absolute length.
function resolveRelativeFontSize(
  length: string,
  getBasePx: () => number,
  getLineHeightPx: () => number = getBasePx,
): string {
  let factor: number;
  let basePx: number;
  if (stringSlice(length, length.length - 1, length.length) === "%") {
    factor = Number(stringSlice(length, 0, length.length - 1)) / 100;
    basePx = getBasePx();
  } else if (
    stringSlice(length, length.length - 2, length.length) === "em" &&
    stringSlice(length, length.length - 3, length.length) !== "rem"
  ) {
    factor = Number(stringSlice(length, 0, length.length - 2));
    basePx = getBasePx();
  } else if (stringSlice(length, length.length - 3, length.length) === "rlh") {
    factor = Number(stringSlice(length, 0, length.length - 3));
    basePx = getLineHeightPx();
  } else if (stringSlice(length, length.length - 2, length.length) === "lh") {
    factor = Number(stringSlice(length, 0, length.length - 2));
    basePx = getLineHeightPx();
  } else {
    return length;
  }
  if (!Number.isFinite(factor) || factor < 0) return length;
  return factor * basePx + "px";
}

function parseFontSize(
  text: string,
  getBasePx: () => number,
  getLineHeightPx?: () => number,
): string | null {
  const s = stringToLowerCase(text.trim());
  if (FONT_SIZE_KEYWORDS.indexOf(s) >= 0) return s;
  const length = normalizeCssLength(s, false, true);
  return length === null ? null : resolveRelativeFontSize(length, getBasePx, getLineHeightPx);
}

function parseLineHeight(text: string): string | null {
  const s = stringToLowerCase(text.trim());
  if (s === "normal") return s;
  if (/^[+]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/.test(s)) {
    const n = Number(s);
    return Number.isFinite(n) && n >= 0 ? s : null;
  }
  return normalizeCssLength(s, false, true);
}

function isCssWhitespaceCode(code: number): boolean {
  return code === 9 || code === 10 || code === 12 || code === 13 || code === 32;
}

function nextFontToken(input: string, start: number): { token: string; end: number } | null {
  const len = input.length;
  let i = start;
  while (i < len && isCssWhitespaceCode(stringCharCodeAt(input, i))) i++;
  if (i >= len) return null;
  const begin = i;
  let quote = 0;
  while (i < len) {
    const code = stringCharCodeAt(input, i);
    if (quote) {
      if (code === 92) {
        i += 2;
        continue;
      }
      if (code === quote) quote = 0;
      i++;
      continue;
    }
    if (code === 34 || code === 39) {
      quote = code;
      i++;
      continue;
    }
    if (isCssWhitespaceCode(code) || code === 47) break;
    i++;
  }
  return { token: stringSlice(input, begin, i), end: i };
}

function normalizeFontFamily(raw: string): string | null {
  const family = raw.trim().replace(/\s+/g, " ");
  if (!family) return null;
  const lower = stringToLowerCase(family);
  if (CSS_WIDE_KEYWORDS.indexOf(lower) >= 0 || lower === "default") return null;
  if (GENERIC_FAMILIES.indexOf(lower) >= 0) return lower;
  const first = stringCharCodeAt(family, 0);
  if (first === 34 || first === 39) {
    const quote = first === 34 ? '"' : "'";
    return family.length >= 2 && stringSlice(family, family.length - 1, family.length) === quote
      ? family
      : null;
  }
  // An unquoted CSS <ident> may start with `-`, `_` or a letter and may contain
  // non-ASCII characters, so `16px 宋体` names a family instead of being dropped.
  if (
    !/^-?[A-Za-z_\u0080-\u{10FFFF}][A-Za-z0-9_\-\u0080-\u{10FFFF}]*(?: -?[A-Za-z_\u0080-\u{10FFFF}][A-Za-z0-9_\-\u0080-\u{10FFFF}]*)*$/u.test(
      family,
    )
  )
    return null;
  return family;
}

function parseFontFamily(text: string): string | null {
  const families: string[] = [];
  let start = 0;
  let quote = 0;
  for (let i = 0; i <= text.length; i++) {
    const code = i < text.length ? stringCharCodeAt(text, i) : 44;
    if (quote) {
      if (code === 92) {
        i++;
        continue;
      }
      if (code === quote) quote = 0;
      continue;
    }
    if (code === 34 || code === 39) {
      quote = code;
      continue;
    }
    if (code !== 44) continue;
    const family = normalizeFontFamily(stringSlice(text, start, i));
    if (family === null) return null;
    families.push(family);
    start = i + 1;
  }
  if (quote !== 0) return null;
  return families.length > 0 ? families.join(", ") : null;
}

// Canonicalizes the font shorthand: validates the size and family, normalizes
// case and whitespace, and drops default style/variant/weight/line-height.
function parseFontShorthand(
  value: unknown,
  getBasePx: () => number = () => 10,
  getLineHeightPx?: () => number,
): string | null {
  const text = String(value).trim();
  if (!text || /[;{}]/.test(text)) return null;

  let style = "normal";
  let variant = "normal";
  let weight = "normal";
  let stretch = "normal";
  let size: string | null = null;
  let familyStart = -1;
  let pos = 0;

  while (true) {
    const next = nextFontToken(text, pos);
    if (!next) break;
    const lower = stringToLowerCase(next.token);
    if (lower === "normal") {
      pos = next.end;
      continue;
    }
    const parsedSize = parseFontSize(next.token, getBasePx, getLineHeightPx);
    if (parsedSize !== null) {
      size = parsedSize;
      familyStart = next.end;
      // CSSOM inserts spaces around the slash. Canvas validates line height but omits it.
      while (isCssWhitespaceCode(stringCharCodeAt(text, familyStart))) familyStart++;
      if (text[familyStart] === "/") {
        const height = nextFontToken(text, familyStart + 1);
        if (!height?.token || parseLineHeight(height.token) === null) return null;
        familyStart = height.end;
      }
      break;
    }
    if (CSS_WIDE_KEYWORDS.indexOf(lower) >= 0) return null;
    if (FONT_STYLES.indexOf(lower) >= 0) {
      style = lower;
    } else if (FONT_VARIANTS.indexOf(lower) >= 0) {
      variant = lower;
    } else if (FONT_STRETCHES.indexOf(lower) >= 0) {
      stretch = lower;
    } else if (isFontWeight(lower)) {
      weight = lower;
    } else {
      return null;
    }
    pos = next.end;
  }

  if (size === null || familyStart < 0) return null;
  const family = parseFontFamily(stringSlice(text, familyStart, text.length).trim());
  if (family === null) return null;

  const parts: string[] = [];
  if (style !== "normal") parts.push(style);
  if (variant !== "normal") parts.push(variant);
  if (weight !== "normal" && weight !== "400") parts.push(weight);
  if (stretch !== "normal") parts.push(stretch);
  parts.push(size);
  parts.push(family);
  return parts.join(" ");
}

function fillRule(v: unknown): "evenodd" | "nonzero" {
  return v === "evenodd" ? "evenodd" : "nonzero";
}

// JSON.stringify turns NaN and Infinity into null, and the renderer drops a
// whole batch that carries a non-finite coordinate. Every path and rectangle
// argument is converted, then non-finite calls are ignored before any
// negative-radius check, matching the canvas algorithm.
function allFinite(values: number[]): boolean {
  for (let i = 0; i < values.length; i++) {
    if (!Number.isFinite(values[i])) return false;
  }
  return true;
}

function pathBuilders(emit: (op: CanvasOp) => void) {
  return {
    closePath() {
      emit({ o: "closePath" });
    },
    moveTo(x: number, y: number) {
      const a = [Number(x), Number(y)];
      if (!allFinite(a)) return;
      emit({ o: "moveTo", a });
    },
    lineTo(x: number, y: number) {
      const a = [Number(x), Number(y)];
      if (!allFinite(a)) return;
      emit({ o: "lineTo", a });
    },
    quadraticCurveTo(cx: number, cy: number, x: number, y: number) {
      const a = [Number(cx), Number(cy), Number(x), Number(y)];
      if (!allFinite(a)) return;
      emit({ o: "quad", a });
    },
    bezierCurveTo(c1x: number, c1y: number, c2x: number, c2y: number, x: number, y: number) {
      const a = [Number(c1x), Number(c1y), Number(c2x), Number(c2y), Number(x), Number(y)];
      if (!allFinite(a)) return;
      emit({ o: "bezier", a });
    },
    arc(x: number, y: number, r: number, a0: number, a1: number, ccw?: boolean) {
      const rr = Number(r);
      const a = [Number(x), Number(y), rr, Number(a0), Number(a1)];
      if (!allFinite(a)) return;
      if (rr < 0) throw domExc("negative radius", "IndexSizeError");
      emit({ o: "arc", a: [a[0], a[1], rr, a[3], a[4], ccw ? 1 : 0] });
    },
    arcTo(x1: number, y1: number, x2: number, y2: number, r: number) {
      const rr = Number(r);
      const a = [Number(x1), Number(y1), Number(x2), Number(y2), rr];
      if (!allFinite(a)) return;
      if (rr < 0) throw domExc("negative radius", "IndexSizeError");
      emit({ o: "arcTo", a });
    },
    // eslint-disable-next-line max-params -- Canvas ellipse keeps its WebIDL signature.
    ellipse(
      x: number,
      y: number,
      rx: number,
      ry: number,
      rot: number,
      a0: number,
      a1: number,
      ccw?: boolean,
    ) {
      const nrx = Number(rx);
      const nry = Number(ry);
      const a = [Number(x), Number(y), nrx, nry, Number(rot), Number(a0), Number(a1)];
      if (!allFinite(a)) return;
      if (nrx < 0 || nry < 0) throw domExc("negative radius", "IndexSizeError");
      emit({ o: "ellipse", a: [a[0], a[1], nrx, nry, a[4], a[5], a[6], ccw ? 1 : 0] });
    },
    rect(x: number, y: number, w: number, h: number) {
      const a = [Number(x), Number(y), Number(w), Number(h)];
      if (!allFinite(a)) return;
      emit({ o: "rect", a });
    },
    roundRect(
      x: number,
      y: number,
      w: number,
      h: number,
      radii?: number | Idl.DOMPointInit | (number | Idl.DOMPointInit)[],
    ) {
      const origin = [
        unrestrictedDouble(x),
        unrestrictedDouble(y),
        unrestrictedDouble(w),
        unrestrictedDouble(h),
      ];
      if (!allFinite(origin)) return;
      const list: unknown[] = radii === undefined ? [0] : Array.isArray(radii) ? radii : [radii];
      if (list.length < 1 || list.length > 4) {
        throw new RangeError("roundRect: 1-4 radii required");
      }
      const pairs = list.map((r) => {
        if ((typeof r === "object" && r !== null) || typeof r === "function") {
          const rx = unrestrictedDouble(("x" in r ? r.x : undefined) ?? 0);
          const ry = unrestrictedDouble(("y" in r ? r.y : undefined) ?? 0);
          if (!allFinite([rx, ry])) return null;
          if (rx < 0 || ry < 0) throw new RangeError("negative radius");
          return [rx, ry];
        }
        const n = unrestrictedDouble(r);
        if (!Number.isFinite(n)) return null;
        if (n < 0) throw new RangeError("negative radius");
        return [n, n];
      });
      if (pairs.some((pair) => pair === null)) return;
      const c = pairs as number[][];
      let corners: number[][];
      if (c.length === 1) corners = [c[0], c[0], c[0], c[0]];
      else if (c.length === 2) corners = [c[0], c[1], c[0], c[1]];
      else if (c.length === 3) corners = [c[0], c[1], c[2], c[1]];
      else corners = c;
      emit({
        o: "roundRect",
        a: [
          origin[0],
          origin[1],
          origin[2],
          origin[3],
          corners[0][0],
          corners[0][1],
          corners[1][0],
          corners[1][1],
          corners[2][0],
          corners[2][1],
          corners[3][0],
          corners[3][1],
        ],
      });
    },
  };
}

const path2dOps = new WeakMap<Path2D, CanvasOp[]>();
const path2dGet = path2dOps.get.bind(path2dOps);
const path2dSet = path2dOps.set.bind(path2dOps);

function opsOf(path: Path2D, method: string): CanvasOp[] {
  const ops = path2dGet(path);
  if (!ops) throw new TypeError(`Path2D.${method}: illegal invocation`);
  return ops;
}

function matrixOps(m: unknown): CanvasOp[] | null {
  if (m === undefined || m === null) return [];
  if (typeof m !== "object") throw new TypeError("Path2D.addPath: transform must be an object");
  const read = (short: string, long: string, dflt: number) =>
    Number(Reflect.get(m, short) ?? Reflect.get(m, long) ?? dflt);
  const v = [
    read("a", "m11", 1),
    read("b", "m12", 0),
    read("c", "m21", 0),
    read("d", "m22", 1),
    read("e", "m41", 0),
    read("f", "m42", 0),
  ];
  if (!v.every(Number.isFinite)) return null;
  return [{ o: "transform", a: v }];
}

type CanvasPathMethods = ReturnType<typeof pathBuilders>;
export interface Path2D extends CanvasPathMethods {}
export class Path2D implements Idl.Path2D {
  constructor(init?: Path2D | string) {
    const ops: CanvasOp[] = [];
    path2dSet(this, ops);
    if (init instanceof Path2D) {
      const added = opsOf(init, "constructor");
      for (let i = 0; i < added.length; i++) appendPrivate(ops, added[i]);
    } else if (init !== undefined) {
      appendPrivate(ops, { o: "svgPath", s: String(init) });
    }
  }

  addPath(path: Idl.Path2D, transform?: Idl.DOMMatrix2DInit): void {
    if (!(path instanceof Path2D)) throw new TypeError("Path2D.addPath: argument is not a Path2D");
    const added = opsOf(path, "addPath");
    const ops = opsOf(this, "addPath");
    const t = matrixOps(transform);
    if (t === null) return;
    const addedLength = added.length;
    if (t.length) appendPrivate(ops, { o: "save" });
    for (let i = 0; i < t.length; i++) appendPrivate(ops, t[i]);
    for (let i = 0; i < addedLength; i++) appendPrivate(ops, added[i]);
    if (t.length) appendPrivate(ops, { o: "restore" });
  }
}

const pathMethodNames = pathBuilders(() => {});
function isPathMethod(name: string): name is keyof typeof pathMethodNames {
  return Object.hasOwn(pathMethodNames, name);
}
for (const name of Object.keys(pathMethodNames)) {
  if (!isPathMethod(name)) continue;
  Object.defineProperty(Path2D.prototype, name, {
    value: function (this: Path2D, ...args: unknown[]) {
      const ops = opsOf(this, name);
      const builders = pathBuilders((op) => appendPrivate(ops, op));
      return Reflect.apply(builders[name], builders, args);
    },
    writable: true,
    configurable: true,
    enumerable: true,
  });
}

const CONTEXT_IMPL = Symbol("kitesurfCanvasContextImpl");

type CanvasHost = {
  _id: number;
  width?: number;
  height?: number;
  isConnected?: boolean;
  __ks2dCtx?: CanvasRenderingContext2DImpl;
};
// setTransform's matrix argument: a DOMMatrix2DInit, or a DOMMatrix with
// the m11..m42 aliases.
type MatrixInput = Idl.DOMMatrix2DInit & {
  m11?: number;
  m12?: number;
  m21?: number;
  m22?: number;
  m41?: number;
  m42?: number;
};

// installContextForwarders defines the interface members on this prototype.
export interface CanvasRenderingContext2DImpl extends Idl.CanvasRenderingContext2D {
  measureText(text: string): TextMetricsImpl;
  fillTextCluster(cluster: unknown, x: number, y: number, options?: TextClusterOptions): void;
  strokeTextCluster(cluster: unknown, x: number, y: number, options?: TextClusterOptions): void;
  __ksFlushForRead(): void;
  __ksConnectedPush(): void;
}

export class CanvasRenderingContext2DImpl implements Idl.CanvasRenderingContext2D {
  constructor() {
    throw new TypeError("Illegal constructor");
  }
}

// Keyed by member name, for the forwarders.
function implOf(self: unknown): Record<string, unknown> {
  const impl: unknown =
    typeof self === "object" && self !== null ? Reflect.get(self, CONTEXT_IMPL) : undefined;
  if (!isRecord(impl)) throw new TypeError("Illegal invocation");
  return impl;
}

function named<F extends Function>(fn: F, name: string, length: number): F {
  Object.defineProperty(fn, "name", { value: name, configurable: true });
  Object.defineProperty(fn, "length", { value: length, configurable: true });
  markBrandWrapped(fn);
  return fn;
}
export function makeCanvas2DContext(canvas: CanvasHost): CanvasRenderingContext2DImpl {
  noteOutlineDemand();
  // installContextForwarders builds this prototype; the symbol binds per-canvas state.
  const ctx = Object.create(CanvasRenderingContext2DImpl.prototype) as CanvasRenderingContext2DImpl;
  Object.defineProperty(ctx, CONTEXT_IMPL, { value: buildContextImpl(canvas) });
  return ctx;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null;
}

function buildContextImpl(canvas: CanvasHost) {
  const dbg = { attempts: 0, pushes: 0, opsSent: 0, last: "" };
  const selfRef = new CtxWeakRef(canvas);
  function isLive(): boolean {
    // Numeric IDs are local to each DomHandle; wrapper identity prevents a stale
    // context from flushing into a different canvas with the same number.
    const entry = canvas2dCache.get(canvas._id);
    return !!entry && entry.deref() === canvas;
  }
  let q: CanvasOp[] = [];
  let pendingFullPut: { w: number; h: number; data: Uint8ClampedArray } | null = null;
  let putStaging: Uint8ClampedArray | null = null;
  let lastPushTs = 0;
  let trailingTimer: ReturnType<typeof setTimeout> | null = null;
  let sizeSent = false;
  let lastDirection = "";
  let lastLang = "";
  let st: CanvasState = defaultState();
  const stack: CanvasState[] = [];

  function curW(): number {
    return Math.max(1, Number(canvas.width) || 300) | 0;
  }
  function curH(): number {
    return Math.max(1, Number(canvas.height) || 150) | 0;
  }

  function sendPendingPut(): void {
    if (!pendingFullPut) return;
    if (!isLive()) {
      pendingFullPut = null;
      dbg.last = "stale";
      return;
    }
    const p = pendingFullPut;
    pendingFullPut = null;
    try {
      const bytes = new Uint8Array(p.data.buffer, p.data.byteOffset, p.data.byteLength);
      dom.canvasPutImageData(canvas._id, 0, 0, p.w, p.h, bytes);
    } catch (e) {
      dbg.last = "put threw: " + errorMessage(e);
    }
  }

  function flushOps(force = false): void {
    if (!isLive()) {
      q = [];
      pendingFullPut = null;
      dbg.last = "stale";
      return;
    }
    sendPendingPut();
    if (q.length === 0) return;
    if (fontHold && q.length < OP_QUEUE_HIGH_WATER * OP_QUEUE_FONT_HOLD_LIMIT_FACTOR) {
      if (!force && batchHasTextOp(q)) {
        heldPushes.add(pushNow);
        dbg.last = "font-hold";
        return;
      }
      if (force) {
        const first = firstNonLatinTextOpIndex(q);
        if (first >= 0) {
          holdOpsFromNonLatin(first);
          return;
        }
      }
    }
    const batch = q;
    q = [];
    sendBatch(batch);
  }

  function holdOpsFromNonLatin(first: number): void {
    if (first > 0) {
      const prefix: CanvasOp[] = [];
      const held: CanvasOp[] = [];
      for (let i = 0; i < q.length; i++) {
        if (i < first) appendPrivate(prefix, q[i]);
        else appendPrivate(held, q[i]);
      }
      q = held;
      sendBatch(prefix);
    }
    // Non-Latin text and later ops replay in order after full outlines load.
    heldPushes.add(pushNow);
    dbg.last = "font-hold";
  }

  function sendBatch(batch: CanvasOp[]): void {
    // Gradient styles were queued by reference so stops added after the
    // assignment still apply; read them now, at flush time. Walk with a plain
    // loop so a page-replaced Array.prototype.map never sees the batch.
    let prepared = batch;
    for (let i = 0; i < batch.length; i++) {
      if (!batch[i].grad) continue;
      prepared = [];
      for (let j = 0; j < batch.length; j++) appendPrivate(prepared, resolveGradientOp(batch[j]));
      break;
    }
    try {
      const rc = dom.canvasApplyOps(canvas._id, stringifyBatch(snapshotBatchValue(prepared)));
      dbg.opsSent += prepared.length;
      dbg.last = "ops rc=" + rc;
    } catch (e) {
      dbg.last = "ops threw: " + errorMessage(e);
    }
  }

  function ensureSize(): void {
    if (!sizeSent) {
      sizeSent = true;
      appendPrivate(q, { o: "resize", a: [curW(), curH()] });
    }
  }

  function enqueue(op: CanvasOp): void {
    if (!isLive()) {
      dbg.last = "stale";
      return;
    }
    sendPendingPut();
    ensureSize();
    appendPrivate(q, op);
    if (q.length >= OP_QUEUE_HIGH_WATER) {
      flushOps();
    }
    schedulePush();
  }

  function withPath2D(path: Path2D, op: CanvasOp): void {
    enqueue({ o: "pathPush" });
    const ops = opsOf(path, op.o);
    for (let i = 0; i < ops.length; i++) enqueue(ops[i]);
    enqueue(op);
    enqueue({ o: "pathPop" });
  }

  function pushNow(): void {
    getInternalState().pendingCanvasPushes.delete(pushNow);
    dbg.attempts++;
    if (!isLive()) {
      dbg.last = "stale";
      return;
    }
    // Avoid allocating a surface for a detached probe; explicit readback still flushes.
    if (!canvas.isConnected) {
      dbg.last = "detached";
      detachedDirty.add(selfRef);
      lastPushTs = Date.now();
      return;
    }
    flushOps();
    try {
      const rc = dom.canvasFlush(canvas._id);
      dbg.last = "flush rc=" + rc;
      if (rc >= 0 && rc !== 2) {
        dbg.pushes++;
        bumpPaintNeutral(canvas._id);
      }
    } catch (e) {
      dbg.last = "flush threw: " + errorMessage(e);
    }
    lastPushTs = Date.now();
  }

  function schedulePush(): void {
    const pending = getInternalState().pendingCanvasPushes;
    if (!pending.has(pushNow)) {
      // Scene recording drains these pushes first, so queued draws can appear in that frame.
      pending.add(pushNow);
      bumpPaintNeutral();
    }
    if (trailingTimer != null) return;
    const wait = pushMinIntervalMs() - (Date.now() - lastPushTs);
    try {
      trailingTimer = setTimeout(
        () => {
          trailingTimer = null;
          pushNow();
        },
        Math.max(0, wait),
      );
    } catch {
      pushNow();
    }
  }

  function resetAll(): void {
    q = [];
    pendingFullPut = null;
    putStaging = null;
    st = defaultState();
    stack.length = 0;
    sizeSent = true;
    lastDirection = "";
    lastLang = "";
    appendPrivate(q, { o: "resize", a: [curW(), curH()] });
    schedulePush();
  }
  for (const prop of ["width", "height"]) {
    let proto = canvas;
    let desc: PropertyDescriptor | undefined;
    while (proto && !desc) {
      desc = Object.getOwnPropertyDescriptor(proto, prop);
      proto = Object.getPrototypeOf(proto);
    }
    const setter = desc?.set;
    if (desc && setter) {
      try {
        Object.defineProperty(canvas, prop, {
          configurable: true,
          enumerable: true,
          get: desc.get,
          set(v: unknown) {
            setter.call(this, v);
            resetAll();
          },
        });
      } catch {}
    }
  }

  for (const meth of ["setAttribute", "removeAttribute", "toggleAttribute"]) {
    const originalMethod: unknown = Reflect.get(canvas, meth);
    if (typeof originalMethod !== "function") continue;
    try {
      Object.defineProperty(canvas, meth, {
        configurable: true,
        writable: true,
        enumerable: false,
        value: function (this: unknown, name: unknown, ...rest: unknown[]) {
          const result: unknown = originalMethod.call(this, name, ...rest);
          const attributeName = String(name).toLowerCase();
          if (attributeName === "width" || attributeName === "height") resetAll();
          return result;
        },
      });
    } catch {}
  }

  function styleSpec(v: unknown): CanvasStyleSpec | null {
    if (typeof v === "string") return { k: "color", c: v };
    if (v instanceof CanvasGradientShim) {
      const g = gradientGet(v);
      if (!g) return null;
      const stops: CanvasGradientSpec["stops"] = [];
      for (let i = 0; i < g.stops.length; i++) appendPrivate(stops, g.stops[i]);
      return { ...g, stops };
    }
    if (v instanceof CanvasPatternShim) {
      const p = patternGet(v);
      return p ? { ...p } : null;
    }
    return null;
  }

  function setStyle(which: "fillStyle" | "strokeStyle", v: unknown): void {
    if (v instanceof CanvasGradientShim) {
      if (!gradientGet(v)) return;
      st[which] = v;
      enqueue({ o: which, grad: v });
      return;
    }
    if (v instanceof CanvasPatternShim) {
      const g = styleSpec(v);
      if (!g) return;
      st[which] = v;
      enqueue({ o: which, g });
      return;
    }
    const css = styleColorCss(v, canvas);
    if (!css) return;
    st[which] = css;
    enqueue({ o: which, g: { k: "color", c: css } });
  }

  function mat(): number[] {
    return st.transform;
  }
  function matMul(m: number[], n: number[]): number[] {
    return [
      m[0] * n[0] + m[2] * n[1],
      m[1] * n[0] + m[3] * n[1],
      m[0] * n[2] + m[2] * n[3],
      m[1] * n[2] + m[3] * n[3],
      m[0] * n[4] + m[2] * n[5] + m[4],
      m[1] * n[4] + m[3] * n[5] + m[5],
    ];
  }

  // An SVG <image> is a CanvasImageSource, but canvasSourceInfo reports only
  // <canvas> and <img>. Resolve the tag through wasm so a page-writable
  // tagName or namespaceURI cannot answer here.
  function isSvgImageElement(id: number): boolean {
    try {
      const info = dom.nodeInfo(id);
      return (
        !!info && info.namespaceURI === SVG_NS && stringToLowerCase(info.localName) === "image"
      );
    } catch {
      return false;
    }
  }

  // A video or SVG <image> is a CanvasImageSource, but the renderer can sample
  // neither. A browser accepts them as a source and draws nothing, so the
  // callers return early instead of rejecting them as a non-source.
  function isPixelLessSource(id: number): boolean {
    if (isSvgImageElement(id)) return true;
    try {
      const info = dom.nodeInfo(id);
      return !!info && stringToLowerCase(info.localName) === "video";
    } catch {
      return false;
    }
  }

  // allowSvgImage stays off for drawImage: the renderer resolves only <img>
  // pixels, so createPattern is the caller that must accept an SVG <image>
  // instead of rejecting it as a non-source.
  function imageSource(img: unknown, allowSvgImage = false): CanvasImageSource | null {
    if (img instanceof ImageBitmapImpl) return materializeBitmap(img);
    if (!img || typeof img !== "object") return null;
    // Resolve source type and URL from wasm instead of trusting page-writable wrapper attributes.
    const id = Reflect.get(img, "_id");
    if (typeof id !== "number" || id < 0) return null;
    let info: { kind: string; src: string } | null;
    try {
      info = dom.canvasSourceInfo(id);
    } catch {
      return null;
    }
    if (!info) {
      return allowSvgImage && isSvgImageElement(id) ? { id, kind: "svgimage" } : null;
    }
    if (info.kind === "canvas") return { id, kind: "canvas" };
    if (info.kind === "img") {
      return { id, kind: "img", oc: isImgOriginClean(id, info.src), src: info.src };
    }
    return null;
  }

  function isPixelLessSourceValue(img: unknown): boolean {
    if (!img || typeof img !== "object") return false;
    const id = Reflect.get(img, "_id");
    return typeof id === "number" && id >= 0 && isPixelLessSource(id);
  }

  // Draw queued operations from a canvas source before the renderer snapshots
  // it. ImageBitmap materialization already flushed its own canvas.
  function flushSourceContext(source: unknown): void {
    if (!isRecord(source)) return;
    const sourceCtx = Reflect.get(source, "__ks2dCtx");
    if (!isRecord(sourceCtx)) return;
    const flush = Reflect.get(sourceCtx, "__ksFlushForRead");
    if (typeof flush !== "function") return;
    try {
      Reflect.apply(flush, sourceCtx, []);
    } catch {}
  }

  let imageOrigin: {
    seq: number;
    id: number;
    src: string;
    baseHref: string;
    loaderHref: string;
    docOrigin: string;
    clean: boolean;
  } | null = null;
  // The document base URL comes from the shim's own DOM and captured URL
  // intrinsics: page code can replace globalThis.location, document and URL,
  // and it can override element getters, so none of those answer here.
  let documentBaseMemo: {
    seq: number;
    fallback: string;
    href: string;
    origin: string;
  } | null = null;
  function nodeAttributes(id: number): string[] {
    try {
      const info = dom.nodeInfo(id);
      return (info && info.attributes) || [];
    } catch {
      return [];
    }
  }
  function nodeLocalName(id: number): string {
    try {
      const info = dom.nodeInfo(id);
      return info && typeof info.localName === "string" ? stringToLowerCase(info.localName) : "";
    } catch {
      return "";
    }
  }
  function nodeAttr(id: number, name: string): string | null {
    const attrs = nodeAttributes(id);
    for (let i = 0; i + 1 < attrs.length; i += 2) {
      if (stringToLowerCase(CanvasString(attrs[i])) === name) return CanvasString(attrs[i + 1]);
    }
    return null;
  }
  // `direction: inherit` resolves against the canvas element's `dir` attribute,
  // then an ancestor's, then the ltr default. An explicit attribute wins even
  // when invalid (`dir` has an ltr invalid-value default), and `auto` is
  // approximated as ltr because the renderer has no content-based resolution.
  function resolveDirection(): "ltr" | "rtl" {
    let id = canvas._id;
    for (let depth = 0; depth < 64 && typeof id === "number" && id > 0; depth++) {
      const dir = nodeAttr(id, "dir");
      if (dir !== null) return stringToLowerCase(dir) === "rtl" ? "rtl" : "ltr";
      try {
        id = dom.parentId(id);
      } catch {
        break;
      }
    }
    return "ltr";
  }
  // The renderer's text alignment reads a concrete direction, so emit it before
  // drawing and only when the used value changes. `inherit` depends on the
  // canvas element's ancestors, which only change with a mutation, so that walk
  // is memoized per mutation sequence instead of running on every text draw.
  let inheritedDirection: { seq: number; value: "ltr" | "rtl" } | null = null;
  function usedDirection(): "ltr" | "rtl" {
    if (st.direction === "rtl" || st.direction === "ltr") return st.direction;
    const seq = getInternalState().mutationSeq | 0;
    if (inheritedDirection && inheritedDirection.seq === seq) return inheritedDirection.value;
    const value = resolveDirection();
    inheritedDirection = { seq, value };
    return value;
  }
  // The renderer measures text against a concrete horizontal alignment, so
  // `start` and `end` resolve through the used direction.
  function resolvedTextAlign(): "left" | "right" | "center" {
    switch (st.textAlign) {
      case "right":
        return "right";
      case "center":
        return "center";
      case "start":
        return usedDirection() === "rtl" ? "right" : "left";
      case "end":
        return usedDirection() === "rtl" ? "left" : "right";
      default:
        return "left";
    }
  }
  function emitDirection(): void {
    const used = usedDirection();
    if (used === lastDirection) return;
    lastDirection = used;
    enqueue({ o: "direction", s: used });
  }
  // `lang: inherit` resolves against the canvas element's own `lang`
  // attribute, then an ancestor's. An explicit empty attribute means "unknown
  // language", so it wins over further ancestors; no attribute at all shapes
  // with the font's default language.
  function resolveLang(): string {
    let id = canvas._id;
    for (let depth = 0; depth < 64 && typeof id === "number" && id > 0; depth++) {
      const lang = nodeAttr(id, "lang");
      if (lang !== null) return lang;
      try {
        id = dom.parentId(id);
      } catch {
        break;
      }
    }
    return "";
  }
  // Like the inherited direction, the resolved language only changes with a
  // mutation, so the ancestor walk is memoized per mutation sequence.
  let inheritedLang: { seq: number; value: string } | null = null;
  function usedLang(): string {
    if (st.lang !== "inherit") return st.lang;
    const seq = getInternalState().mutationSeq | 0;
    if (inheritedLang && inheritedLang.seq === seq) return inheritedLang.value;
    const value = resolveLang();
    inheritedLang = { seq, value };
    return value;
  }
  function emitLang(): void {
    const used = usedLang();
    if (used === lastLang) return;
    lastLang = used;
    enqueue({ o: "lang", s: used });
  }
  function resolveDocumentBaseHref(fallback: string): string {
    try {
      const baseId = dom.querySelector("base[href]");
      if (baseId <= 0) return fallback;
      const attrs = nodeAttributes(baseId);
      for (let i = 0; i + 1 < attrs.length; i += 2) {
        if (stringToLowerCase(CanvasString(attrs[i])) !== "href") continue;
        const href = CanvasString(attrs[i + 1]);
        return href === "" ? fallback : urlHref(new CanvasURL(href, fallback));
      }
    } catch {}
    return fallback;
  }
  function documentBase(): { href: string; origin: string } {
    // The committed document URL is not page-writable.
    const fallback = getDocumentUrl();
    const seq = getInternalState().mutationSeq | 0;
    if (
      documentBaseMemo &&
      documentBaseMemo.seq === seq &&
      documentBaseMemo.fallback === fallback
    ) {
      return documentBaseMemo;
    }
    let origin = "";
    try {
      const parsed = urlOrigin(new CanvasURL(fallback));
      if (parsed !== "null") origin = parsed;
    } catch {}
    documentBaseMemo = {
      seq,
      fallback,
      href: resolveDocumentBaseHref(fallback),
      origin,
    };
    return documentBaseMemo;
  }
  // Mirrors the loader's whitespace-anchored srcset scan (blitz
  // pick_srcset_candidate): skip separators, read a non-whitespace URL token,
  // strip a trailing comma, then skip the descriptor up to the next comma.
  function forEachSrcsetCandidate(srcset: string, visit: (url: string) => void): void {
    const len = srcset.length;
    let i = 0;
    while (i < len) {
      let c = 0;
      while (i < len) {
        c = stringCharCodeAt(srcset, i);
        if (c === 44 || c === 9 || c === 10 || c === 12 || c === 13 || c === 32) i++;
        else break;
      }
      if (i >= len) break;
      const start = i;
      while (i < len) {
        c = stringCharCodeAt(srcset, i);
        if (c === 9 || c === 10 || c === 12 || c === 13 || c === 32) break;
        i++;
      }
      let end = i;
      if (end > start && stringCharCodeAt(srcset, end - 1) === 44) end--;
      if (end > start) visit(stringSlice(srcset, start, end));
      while (i < len && stringCharCodeAt(srcset, i) !== 44) i++;
    }
  }
  function isCandidateClean(url: string, baseHref: string, docOrigin: string): boolean {
    try {
      const abs = new CanvasURL(url, baseHref);
      const protocol = urlProtocol(abs);
      if (protocol === "data:" || protocol === "blob:") return true;
      return docOrigin !== "" && urlOrigin(abs) === docOrigin;
    } catch {
      return false;
    }
  }
  function isImgOriginClean(id: number, src: string): boolean {
    const seq = getInternalState().mutationSeq | 0;
    const base = documentBase();
    const loaderHref = getDocumentUrl();
    if (
      imageOrigin &&
      imageOrigin.seq === seq &&
      imageOrigin.id === id &&
      imageOrigin.src === src &&
      imageOrigin.baseHref === base.href &&
      imageOrigin.loaderHref === loaderHref &&
      imageOrigin.docOrigin === base.origin
    ) {
      return imageOrigin.clean;
    }
    // Every URL the loader can fetch for this <img>: its src, its srcset
    // candidates, and the srcset candidates of the <picture> sources before it
    // (blitz select_image_url). Deciding from the src attribute alone misses the
    // URL the pixels came from.
    let clean = true;
    const visit = (url: string): void => {
      if (!clean) return;
      // The loader resolves against the document URL and ignores <base>, so that
      // resolution decides; <base> stays a second, conservative input.
      if (
        !isCandidateClean(url, loaderHref, base.origin) ||
        (base.href !== loaderHref && !isCandidateClean(url, base.href, base.origin))
      ) {
        clean = false;
      }
    };
    if (src) visit(src);
    forEachSrcsetCandidate(nodeAttr(id, "srcset") ?? "", visit);
    let parent = -1;
    try {
      parent = dom.parentId(id);
    } catch {}
    if (parent > 0 && nodeLocalName(parent) === "picture") {
      try {
        const children = dom.childIds(parent);
        for (let i = 0; i < children.length; i++) {
          const child = children[i];
          if (typeof child !== "number") continue;
          if (child === id) break;
          if (nodeLocalName(child) !== "source") continue;
          forEachSrcsetCandidate(nodeAttr(child, "srcset") ?? "", visit);
        }
      } catch {}
    }
    imageOrigin = {
      seq,
      id,
      src,
      baseHref: base.href,
      loaderHref,
      docOrigin: base.origin,
      clean,
    };
    return clean;
  }

  const ctx = {
    canvas,
    __ksDbg: dbg,

    get fillStyle() {
      return st.fillStyle;
    },
    set fillStyle(v: string | Idl.CanvasGradient | Idl.CanvasPattern) {
      setStyle("fillStyle", v);
    },
    get strokeStyle() {
      return st.strokeStyle;
    },
    set strokeStyle(v: string | Idl.CanvasGradient | Idl.CanvasPattern) {
      setStyle("strokeStyle", v);
    },

    get shadowColor() {
      return st.shadowColor;
    },
    set shadowColor(v: string) {
      const css = styleColorCss(v, canvas);
      if (!css) return;
      st.shadowColor = css;
      enqueue({ o: "shadowColor", g: { k: "color", c: css } });
    },
    get shadowBlur() {
      return st.shadowBlur;
    },
    set shadowBlur(v: number) {
      const n = Number(v);
      if (Number.isFinite(n) && n >= 0) {
        st.shadowBlur = n;
        enqueue({ o: "shadowBlur", a: [n] });
      }
    },
    get shadowOffsetX() {
      return st.shadowOffsetX;
    },
    set shadowOffsetX(v: number) {
      const n = Number(v);
      if (Number.isFinite(n)) {
        st.shadowOffsetX = n;
        enqueue({ o: "shadowOffsetX", a: [n] });
      }
    },
    get shadowOffsetY() {
      return st.shadowOffsetY;
    },
    set shadowOffsetY(v: number) {
      const n = Number(v);
      if (Number.isFinite(n)) {
        st.shadowOffsetY = n;
        enqueue({ o: "shadowOffsetY", a: [n] });
      }
    },

    get globalAlpha() {
      return st.globalAlpha;
    },
    set globalAlpha(v: number) {
      const n = Number(v);
      if (Number.isFinite(n) && n >= 0 && n <= 1) {
        st.globalAlpha = n;
        enqueue({ o: "alpha", a: [n] });
      }
    },
    get globalCompositeOperation() {
      return st.globalCompositeOperation;
    },
    set globalCompositeOperation(v: string) {
      const s = String(v);
      if (COMPOSITES.indexOf(s) >= 0) {
        st.globalCompositeOperation = s;
        enqueue({ o: "composite", s });
      }
    },

    get lineWidth() {
      return st.lineWidth;
    },
    set lineWidth(v: number) {
      const n = Number(v);
      if (Number.isFinite(n) && n > 0) {
        st.lineWidth = n;
        enqueue({ o: "lineWidth", a: [n] });
      }
    },
    // The enum setters take the IDL enum; the state keeps the keyword they
    // validated as a string.
    get lineCap(): string {
      return st.lineCap;
    },
    set lineCap(v: Idl.CanvasLineCap) {
      const s = String(v);
      if (LINE_CAPS.indexOf(s) >= 0) {
        st.lineCap = s;
        enqueue({ o: "lineCap", s });
      }
    },
    get lineJoin(): string {
      return st.lineJoin;
    },
    set lineJoin(v: Idl.CanvasLineJoin) {
      const s = String(v);
      if (LINE_JOINS.indexOf(s) >= 0) {
        st.lineJoin = s;
        enqueue({ o: "lineJoin", s });
      }
    },
    get miterLimit() {
      return st.miterLimit;
    },
    set miterLimit(v: number) {
      const n = Number(v);
      if (Number.isFinite(n) && n > 0) {
        st.miterLimit = n;
        enqueue({ o: "miterLimit", a: [n] });
      }
    },
    setLineDash(segments: number[]) {
      const arr = Array.from(segments ?? [], Number);
      if (arr.some((v) => !Number.isFinite(v) || v < 0)) return;
      st.lineDash = arr.length % 2 === 1 ? arr.concat(arr) : arr;
      enqueue({ o: "lineDash", a: st.lineDash });
    },
    getLineDash() {
      return st.lineDash.slice();
    },
    get lineDashOffset() {
      return st.lineDashOffset;
    },
    set lineDashOffset(v: number) {
      const n = Number(v);
      if (Number.isFinite(n)) {
        st.lineDashOffset = n;
        enqueue({ o: "lineDashOffset", a: [n] });
      }
    },

    get font() {
      return st.font;
    },
    set font(v: string) {
      const text = String(v);
      // The base size and line-height are read only when the shorthand has a
      // relative size token.
      const s = parseFontShorthand(
        text,
        () => canvasFontSizePx(canvas),
        () => canvasLineHeightPx(canvas),
      );
      if (s !== null) {
        st.font = s;
        enqueue({ o: "font", s });
      }
    },
    get textAlign(): string {
      return st.textAlign;
    },
    set textAlign(v: Idl.CanvasTextAlign) {
      const s = String(v);
      if (TEXT_ALIGNS.indexOf(s) >= 0) {
        st.textAlign = s;
        enqueue({ o: "textAlign", s });
      }
    },
    get textBaseline(): string {
      return st.textBaseline;
    },
    set textBaseline(v: Idl.CanvasTextBaseline) {
      const s = String(v);
      if (TEXT_BASELINES.indexOf(s) >= 0) {
        st.textBaseline = s;
        enqueue({ o: "textBaseline", s });
      }
    },
    get imageSmoothingEnabled() {
      return st.imageSmoothingEnabled;
    },
    set imageSmoothingEnabled(v: boolean) {
      st.imageSmoothingEnabled = !!v;
      enqueue({ o: "smoothing", a: [v ? 1 : 0] });
    },
    get imageSmoothingQuality(): string {
      return st.imageSmoothingQuality;
    },
    set imageSmoothingQuality(v: Idl.ImageSmoothingQuality) {
      const s = String(v);
      if (["low", "medium", "high"].indexOf(s) >= 0) st.imageSmoothingQuality = s;
    },

    get letterSpacing() {
      return st.letterSpacing;
    },
    set letterSpacing(v: string) {
      const s = parseCssSpacing(v, false);
      if (s !== null) st.letterSpacing = s;
    },
    get wordSpacing() {
      return st.wordSpacing;
    },
    set wordSpacing(v: string) {
      const s = parseCssSpacing(v, false);
      if (s !== null) st.wordSpacing = s;
    },
    get fontKerning(): string {
      return st.fontKerning;
    },
    set fontKerning(v: Idl.CanvasFontKerning) {
      const s = String(v);
      if (["auto", "normal", "none"].indexOf(s) >= 0) {
        st.fontKerning = s;
        enqueue({ o: "fontKerning", s });
      }
    },
    get fontStretch(): string {
      return st.fontStretch;
    },
    set fontStretch(v: Idl.CanvasFontStretch) {
      const s = String(v);
      if (
        [
          "ultra-condensed",
          "extra-condensed",
          "condensed",
          "semi-condensed",
          "normal",
          "semi-expanded",
          "expanded",
          "extra-expanded",
          "ultra-expanded",
        ].indexOf(s) >= 0
      )
        st.fontStretch = s;
    },
    get fontVariantCaps(): string {
      return st.fontVariantCaps;
    },
    set fontVariantCaps(v: Idl.CanvasFontVariantCaps) {
      const s = String(v);
      if (
        [
          "normal",
          "small-caps",
          "all-small-caps",
          "petite-caps",
          "all-petite-caps",
          "unicase",
          "titling-caps",
        ].indexOf(s) >= 0
      ) {
        st.fontVariantCaps = s;
      }
    },
    get textRendering(): string {
      return st.textRendering;
    },
    set textRendering(v: Idl.CanvasTextRendering) {
      const s = String(v);
      if (["auto", "optimizeSpeed", "optimizeLegibility", "geometricPrecision"].indexOf(s) >= 0)
        st.textRendering = s;
    },
    get direction(): string {
      return st.direction;
    },
    set direction(v: Idl.CanvasDirection) {
      const s = String(v);
      if (["ltr", "rtl", "inherit"].indexOf(s) >= 0) {
        st.direction = s;
        // The used direction is emitted before the next text draw, and the
        // inherited resolution is re-read after an explicit direction change.
        inheritedDirection = null;
      }
    },
    get lang(): string {
      return st.lang;
    },
    set lang(v: string) {
      // `lang` is a free-form BCP 47 tag, so every string is kept as given:
      // there is no invalid value, and `""` is the explicit "unknown language".
      st.lang = String(v);
      // The resolved language is re-read after an explicit change.
      inheritedLang = null;
    },

    save() {
      stack.push({ ...st, lineDash: st.lineDash.slice(), transform: st.transform.slice() });
      enqueue({ o: "save" });
    },
    restore() {
      const saved = stack.pop();
      if (saved) st = saved;
      // The renderer restores its own direction and language; drop the memos
      // so the next text draw re-emits the used values.
      lastDirection = "";
      lastLang = "";
      enqueue({ o: "restore" });
    },
    reset() {
      // A resize resets the surface state and clears its pixels.
      resetAll();
    },

    setTransform(
      a?: MatrixInput | number,
      b?: number,
      c?: number,
      d?: number,
      e?: number,
      f?: number,
    ) {
      let m: number[];
      if (typeof a === "object" && a) {
        m = [
          a.a ?? a.m11 ?? 1,
          a.b ?? a.m12 ?? 0,
          a.c ?? a.m21 ?? 0,
          a.d ?? a.m22 ?? 1,
          a.e ?? a.m41 ?? 0,
          a.f ?? a.m42 ?? 0,
        ].map(Number);
      } else {
        m = [a, b, c, d, e, f].map(Number);
      }
      if (m.some((v) => !Number.isFinite(v))) return;
      st.transform = m;
      enqueue({ o: "setTransform", a: m });
    },
    transform(a: number, b: number, c: number, d: number, e: number, f: number) {
      const m = [a, b, c, d, e, f].map(Number);
      if (m.some((v) => !Number.isFinite(v))) return;
      st.transform = matMul(mat(), m);
      enqueue({ o: "transform", a: m });
    },
    resetTransform() {
      st.transform = [1, 0, 0, 1, 0, 0];
      enqueue({ o: "resetTransform" });
    },
    translate(x: number, y: number) {
      const m = [Number(x), Number(y)];
      if (m.some((v) => !Number.isFinite(v))) return;
      st.transform = matMul(mat(), [1, 0, 0, 1, m[0], m[1]]);
      enqueue({ o: "translate", a: m });
    },
    scale(x: number, y: number) {
      const m = [Number(x), Number(y)];
      if (m.some((v) => !Number.isFinite(v))) return;
      st.transform = matMul(mat(), [m[0], 0, 0, m[1], 0, 0]);
      enqueue({ o: "scale", a: m });
    },
    rotate(angle: number) {
      const radians = Number(angle);
      if (!Number.isFinite(radians)) return;
      const cos = Math.cos(radians);
      const sin = Math.sin(radians);
      st.transform = matMul(mat(), [cos, sin, -sin, cos, 0, 0]);
      enqueue({ o: "rotate", a: [radians] });
    },
    getTransform() {
      const m = st.transform;
      return {
        a: m[0],
        b: m[1],
        c: m[2],
        d: m[3],
        e: m[4],
        f: m[5],
        m11: m[0],
        m12: m[1],
        m21: m[2],
        m22: m[3],
        m41: m[4],
        m42: m[5],
        is2D: true,
        isIdentity:
          m[0] === 1 && m[1] === 0 && m[2] === 0 && m[3] === 1 && m[4] === 0 && m[5] === 0,
      };
    },

    fillRect(x: number, y: number, w: number, h: number) {
      const a = [Number(x), Number(y), Number(w), Number(h)];
      if (!allFinite(a)) return;
      enqueue({ o: "fillRect", a });
    },
    strokeRect(x: number, y: number, w: number, h: number) {
      const a = [Number(x), Number(y), Number(w), Number(h)];
      if (!allFinite(a)) return;
      enqueue({ o: "strokeRect", a });
    },
    clearRect(x: number, y: number, w: number, h: number) {
      const a = [Number(x), Number(y), Number(w), Number(h)];
      if (!allFinite(a)) return;
      enqueue({ o: "clearRect", a });
    },

    beginPath() {
      enqueue({ o: "beginPath" });
    },
    ...pathBuilders(enqueue),
    fill(pathOrRule?: Idl.Path2D | Idl.CanvasFillRule, rule?: Idl.CanvasFillRule) {
      if (pathOrRule instanceof Path2D) withPath2D(pathOrRule, { o: "fill", s: fillRule(rule) });
      else enqueue({ o: "fill", s: fillRule(pathOrRule) });
    },
    stroke(path?: Idl.Path2D) {
      if (path instanceof Path2D) withPath2D(path, { o: "stroke" });
      else enqueue({ o: "stroke" });
    },
    clip(pathOrRule?: Idl.Path2D | Idl.CanvasFillRule, rule?: Idl.CanvasFillRule) {
      if (pathOrRule instanceof Path2D) withPath2D(pathOrRule, { o: "clip", s: fillRule(rule) });
      else enqueue({ o: "clip", s: fillRule(pathOrRule) });
    },
    isPointInPath(
      pathOrX: Idl.Path2D | number,
      xOrY?: number,
      yOrRule?: number | Idl.CanvasFillRule,
      maybeRule?: Idl.CanvasFillRule,
    ) {
      // The path overload requires a Path2D plus x and y; any other
      // four-argument call matches no overload and is a TypeError.
      const path = pathOrX instanceof Path2D && arguments.length >= 3 ? pathOrX : null;
      if (!path && arguments.length > 3) {
        throw new TypeError("isPointInPath: invalid arguments");
      }
      const rule = path ? maybeRule : yOrRule;
      if (rule !== undefined && rule !== "nonzero" && rule !== "evenodd") {
        throw new TypeError("isPointInPath: invalid fill rule");
      }
      const [x, y] = path ? [xOrY, yOrRule] : [pathOrX, xOrY];
      const nx = unrestrictedDouble(x);
      const ny = unrestrictedDouble(y);
      if (!Number.isFinite(nx) || !Number.isFinite(ny)) return false;
      if (path) {
        enqueue({ o: "pathPush" });
        const pathOps = opsOf(path, "isPointInPath");
        for (let i = 0; i < pathOps.length; i++) enqueue(pathOps[i]);
      }
      flushOps(true);
      try {
        return !!dom.canvasIsPointInPath(canvas._id, nx, ny, fillRule(rule) === "evenodd");
      } catch {
        return false;
      } finally {
        if (path) enqueue({ o: "pathPop" });
      }
    },
    isPointInStroke(pathOrX: Idl.Path2D | number, xOrY?: number, y?: number) {
      // The numeric overload takes two arguments; the path overload takes a
      // Path2D plus x and y. Anything else matches no overload and is a TypeError.
      if (arguments.length < 2) throw new TypeError("2 arguments required");
      const path = pathOrX instanceof Path2D && arguments.length >= 3 ? pathOrX : null;
      if (!path && arguments.length > 2) {
        throw new TypeError("parameter 1 is not of type 'Path2D'");
      }
      const [x, py] = path ? [xOrY, y] : [pathOrX, xOrY];
      const nx = unrestrictedDouble(x);
      const ny = unrestrictedDouble(py);
      if (!Number.isFinite(nx) || !Number.isFinite(ny)) return false;
      if (path) {
        enqueue({ o: "pathPush" });
        const pathOps = opsOf(path, "isPointInStroke");
        for (let i = 0; i < pathOps.length; i++) enqueue(pathOps[i]);
      }
      flushOps(true);
      try {
        // The engine hook is optional until the wasm build exports it.
        const stroke: unknown = Reflect.get(dom, "canvasIsPointInStroke");
        return typeof stroke === "function"
          ? !!Reflect.apply(stroke, dom, [canvas._id, nx, ny])
          : false;
      } catch {
        return false;
      } finally {
        if (path) enqueue({ o: "pathPop" });
      }
    },

    fillText(text: string, x: number, y: number, maxWidth?: number) {
      const a = [Number(x), Number(y)];
      if (!allFinite(a)) return;
      if (maxWidth !== undefined) {
        const width = Number(maxWidth);
        if (!Number.isFinite(width)) return;
        a.push(width);
      }
      noteOutlineDemand();
      emitDirection();
      emitLang();
      enqueue({ o: "fillText", s: String(text), a });
    },
    strokeText(text: string, x: number, y: number, maxWidth?: number) {
      const a = [Number(x), Number(y)];
      if (!allFinite(a)) return;
      if (maxWidth !== undefined) {
        const width = Number(maxWidth);
        if (!Number.isFinite(width)) return;
        a.push(width);
      }
      noteOutlineDemand();
      emitDirection();
      emitLang();
      enqueue({ o: "strokeText", s: String(text), a });
    },
    measureText(text: string) {
      let fontsReady = true;
      try {
        fontsReady = ksInternals.demandDeferredFonts?.() ?? true;
      } catch {
        fontsReady = true;
      }
      const fallback: TextMetricsLike = {
        width: 0,
        actualBoundingBoxLeft: 0,
        actualBoundingBoxRight: 0,
        actualBoundingBoxAscent: 0,
        actualBoundingBoxDescent: 0,
        fontBoundingBoxAscent: 0,
        fontBoundingBoxDescent: 0,
        emHeightAscent: 0,
        emHeightDescent: 0,
        hangingBaseline: 0,
        ideographicBaseline: 0,
        alphabeticBaseline: 0,
      };
      let resolvedAlign: "left" | "right" | "center" = "left";
      let direction: "ltr" | "rtl" = "ltr";
      try {
        resolvedAlign = resolvedTextAlign();
        direction = usedDirection();
      } catch {}
      const data: TextMetricsData = {
        text: String(text ?? ""),
        align: st.textAlign,
        resolvedAlign,
        baseline: st.textBaseline,
        direction,
        width: 0,
        ascent: 0,
        descent: 0,
        hanging: 0,
        ideographic: 0,
        inkDelta: 0,
        clusters: [],
      };
      if (!fontsReady) return new TextMetricsImpl(fallback, data);
      try {
        // The engine hook is optional until the wasm build takes these arguments.
        const measure: unknown = Reflect.get(dom, "canvasMeasureText");
        if (typeof measure !== "function") return new TextMetricsImpl(fallback, data);
        const raw: unknown = JSON.parse(
          Reflect.apply(measure, dom, [
            data.text,
            st.font,
            st.letterSpacing,
            st.wordSpacing,
            resolvedAlign,
            usedLang(),
            st.fontKerning,
          ]),
        );
        if (!isRecord(raw)) return new TextMetricsImpl(fallback, data);
        // Forward every metric the renderer reports; the em heights and
        // baselines stay at the fallback until it emits them.
        const out: TextMetricsLike = { ...fallback };
        for (const key of Object.keys(fallback) as (keyof TextMetricsLike)[]) {
          const value = Reflect.get(raw, key);
          if (typeof value === "number") out[key] = value;
        }
        data.width = out.width;
        data.ascent = out.fontBoundingBoxAscent;
        data.descent = out.fontBoundingBoxDescent;
        data.hanging = out.hangingBaseline;
        data.ideographic = out.ideographicBaseline;
        data.inkDelta = clusterNumber(Reflect.get(raw, "inkDelta"));
        data.clusters = parseEngineClusters(Reflect.get(raw, "clusters"));
        return new TextMetricsImpl(out, data);
      } catch {
        return new TextMetricsImpl(fallback, data);
      }
    },

    fillTextCluster(cluster: unknown, x: number, y: number, options?: TextClusterOptions) {
      const state = clusterState.get(cluster as object);
      if (!state) throw new TypeError("fillTextCluster: argument is not a TextCluster");
      const d = textMetricsData.get(state.metrics);
      if (!d) return;
      const px = unrestrictedDouble(x);
      const py = unrestrictedDouble(y);
      if (!Number.isFinite(px) || !Number.isFinite(py)) return;
      const opts = options ?? {};
      const effX = opts.x !== undefined ? unrestrictedDouble(opts.x) : state.x;
      const effY = opts.y !== undefined ? unrestrictedDouble(opts.y) : state.y;
      if (!Number.isFinite(effX) || !Number.isFinite(effY)) return;
      const effAlign = typeof opts.align === "string" ? opts.align : state.align;
      const effBaseline = typeof opts.baseline === "string" ? opts.baseline : state.baseline;
      // Draw with the context's current align and baseline, but place the text
      // so the cluster's own anchor lands where the caller asked for it.
      const ax = px + effX;
      const ay = py + effY;
      const width = state.cluster.width;
      const drawX =
        ax -
        alignOffset(width, effAlign, d.direction) +
        alignOffset(width, resolvedTextAlign(), d.direction);
      const drawY =
        ay - fontBaselineOffset(st.textBaseline, d) + fontBaselineOffset(effBaseline, d);
      noteOutlineDemand();
      emitDirection();
      emitLang();
      enqueue({
        o: "fillText",
        s: d.text.slice(state.cluster.start, state.cluster.end),
        a: [drawX, drawY],
      });
    },

    strokeTextCluster(cluster: unknown, x: number, y: number, options?: TextClusterOptions) {
      const state = clusterState.get(cluster as object);
      if (!state) throw new TypeError("strokeTextCluster: argument is not a TextCluster");
      const d = textMetricsData.get(state.metrics);
      if (!d) return;
      const px = unrestrictedDouble(x);
      const py = unrestrictedDouble(y);
      if (!Number.isFinite(px) || !Number.isFinite(py)) return;
      const opts = options ?? {};
      const effX = opts.x !== undefined ? unrestrictedDouble(opts.x) : state.x;
      const effY = opts.y !== undefined ? unrestrictedDouble(opts.y) : state.y;
      if (!Number.isFinite(effX) || !Number.isFinite(effY)) return;
      const effAlign = typeof opts.align === "string" ? opts.align : state.align;
      const effBaseline = typeof opts.baseline === "string" ? opts.baseline : state.baseline;
      const ax = px + effX;
      const ay = py + effY;
      const width = state.cluster.width;
      const drawX =
        ax -
        alignOffset(width, effAlign, d.direction) +
        alignOffset(width, resolvedTextAlign(), d.direction);
      const drawY =
        ay - fontBaselineOffset(st.textBaseline, d) + fontBaselineOffset(effBaseline, d);
      noteOutlineDemand();
      emitDirection();
      emitLang();
      enqueue({
        o: "strokeText",
        s: d.text.slice(state.cluster.start, state.cluster.end),
        a: [drawX, drawY],
      });
    },

    createLinearGradient(x0: number, y0: number, x1: number, y1: number) {
      const v = [x0, y0, x1, y1].map(Number);
      if (!allFinite(v)) throw new TypeError("gradient coordinates must be finite");
      return new CanvasGradientShim(CANVAS_STYLE_TOKEN, { k: "linear", v, stops: [] });
    },
    createRadialGradient(x0: number, y0: number, r0: number, x1: number, y1: number, r1: number) {
      const v = [x0, y0, r0, x1, y1, r1].map(Number);
      if (!allFinite(v)) throw new TypeError("gradient coordinates must be finite");
      if (v[2] < 0 || v[5] < 0) throw domExc("negative radius", "IndexSizeError");
      return new CanvasGradientShim(CANVAS_STYLE_TOKEN, { k: "radial", v, stops: [] });
    },
    createConicGradient(startAngle: number, x: number, y: number) {
      const v = [startAngle, x, y].map(Number);
      if (!allFinite(v)) throw new TypeError("gradient coordinates must be finite");
      return new CanvasGradientShim(CANVAS_STYLE_TOKEN, { k: "conic", v, stops: [] });
    },
    createPattern(image: unknown, repetition?: string) {
      // [LegacyNullToEmptyString]: null becomes "", but undefined stays
      // "undefined" and is not a valid repetition keyword.
      let rep: string;
      if (repetition === undefined) rep = "undefined";
      else if (repetition === null) rep = "";
      else rep = String(repetition);
      if (rep === "") rep = "repeat";
      if (["repeat", "repeat-x", "repeat-y", "no-repeat"].indexOf(rep) < 0) {
        throw domExc("invalid repetition", "SyntaxError");
      }
      if (
        image === null ||
        image === undefined ||
        (typeof image !== "object" && typeof image !== "function")
      ) {
        throw new TypeError("createPattern: image is not a CanvasImageSource");
      }
      const src = imageSource(image, true);
      // A video with no frame is a valid source that simply makes no pattern.
      if (!src) {
        if (isPixelLessSourceValue(image)) return null;
        throw new TypeError("createPattern: image is not a CanvasImageSource");
      }
      if (src.kind === "svgimage") {
        // An SVG <image> is a CanvasImageSource, but the shim exposes no
        // decoded size for one and the renderer resolves only <img> pixels.
        // A source that cannot be decoded makes no pattern: return null, as
        // for an <img> that is incomplete, broken, or zero-sized.
        return null;
      }
      if (src.kind === "canvas") {
        const width = Number(Reflect.get(image, "width"));
        const height = Number(Reflect.get(image, "height"));
        if (!(width > 0) || !(height > 0)) {
          throw domExc("zero-sized canvas", "InvalidStateError");
        }
        flushSourceContext(image);
      }
      if (src.kind === "img") {
        // An image with no source is not an error; it simply cannot make a
        // pattern yet. The wasm-resolved src is authoritative, so a forged
        // page attribute cannot turn a missing source into a pattern.
        if (!src.src) {
          const srcsetAttr = nodeAttr(src.id, "srcset");
          if (srcsetAttr === null || srcsetAttr === "") return null;
        }
        if (!Reflect.get(image, "complete")) return null;
        const naturalWidth = Number(Reflect.get(image, "naturalWidth"));
        const naturalHeight = Reflect.get(image, "naturalHeight");
        const badWidth = !(naturalWidth > 0);
        const badHeight = typeof naturalHeight === "number" && !(naturalHeight > 0);
        if (badWidth || badHeight) {
          // A broken request has no decoded size at all; a zero-sized SVG
          // still reports [0, height] and simply cannot make a pattern.
          let size: ArrayLike<number> | null = null;
          try {
            size = dom.imageNaturalSize(src.id);
          } catch {}
          if (!size || size.length < 2) {
            throw domExc("broken image", "InvalidStateError");
          }
          return null;
        }
      }
      // A clean source is copied at creation so later changes cannot repaint
      // the pattern. A tainted source keeps the live id: the renderer
      // propagates its taint, and copying would paint a clean empty tile.
      let patternSrc: CanvasImageSource = src;
      let snapshotCanvas: CanvasElementLike | null = null;
      let clean = true;
      if (src.kind === "canvas") {
        try {
          clean = !!dom.canvasIsOriginClean(src.id);
        } catch {}
      } else if (src.kind === "img") {
        clean = src.oc;
      }
      if (clean && !(image instanceof ImageBitmapImpl)) {
        const snapshot = snapshotPatternSource(src, image);
        if (snapshot) {
          patternSrc = snapshot.src;
          snapshotCanvas = snapshot.canvas;
        }
      }
      const spec: CanvasPatternSpec = {
        k: "pattern",
        id: patternSrc.id,
        rep: patternSrc.kind + ":" + rep,
      };
      if (patternSrc.kind === "img" && !patternSrc.oc) defineFlag(spec, "oc", false);
      const pattern = new CanvasPatternShim(CANVAS_STYLE_TOKEN, spec);
      if (snapshotCanvas) patternSnapshots.set(pattern, snapshotCanvas);
      return pattern;
    },

    drawImage(img: unknown, ...args: number[]) {
      if (
        img === null ||
        img === undefined ||
        (typeof img !== "object" && typeof img !== "function")
      ) {
        throw new TypeError("drawImage: image is not a CanvasImageSource");
      }
      const src = imageSource(img);
      // A video with no frame, or an SVG <image>, is a valid source that draws nothing.
      if (!src) {
        if (isPixelLessSourceValue(img)) return;
        throw new TypeError("drawImage: image is not a CanvasImageSource");
      }
      let srcWidth = 0;
      let srcHeight = 0;
      if (src.kind === "canvas") {
        srcWidth = Number(Reflect.get(img, "width"));
        srcHeight = Number(Reflect.get(img, "height"));
        if (!(img instanceof ImageBitmapImpl) && (!(srcWidth > 0) || !(srcHeight > 0))) {
          throw domExc("zero-sized canvas", "InvalidStateError");
        }
      }
      // The renderer selects the overload from the argument count: 2 is the
      // 3-argument form (no destination size), 4 the 5-argument form (no source
      // rectangle), 8 the 9-argument form. A sentinel would collide with a real
      // negative argument.
      let a: number[];
      if (args.length >= 8) {
        a = args.slice(0, 8).map(Number);
      } else if (args.length >= 4) {
        a = [Number(args[0]), Number(args[1]), Number(args[2]), Number(args[3])];
      } else {
        a = [Number(args[0]), Number(args[1])];
      }
      if (!allFinite(a)) return;
      if (src.kind === "canvas") flushSourceContext(img);
      const op: CanvasOp = { o: "drawImage", s: src.kind, id: src.id, a };
      if (src.kind === "canvas") {
        op.sw = srcWidth;
        op.sh = srcHeight;
      }
      if (src.kind === "img" && !src.oc) defineFlag(op, "oc", false);
      enqueue(op);
      flushOps();
    },

    createImageData(a: unknown, b?: unknown) {
      if (a === null) throw new TypeError("createImageData: null is not an ImageData");
      if (typeof a === "object") {
        if (!isImageDataValue(a)) {
          throw new TypeError("createImageData: argument is not an ImageData");
        }
        return makeImageData(a.width, a.height);
      }
      if (b === undefined) throw new TypeError("createImageData: height is required");
      const width = imageDataDimension(a);
      const height = imageDataDimension(b);
      if (width === 0 || height === 0) throw domExc("zero-size", "IndexSizeError");
      return makeImageData(width, height);
    },

    putImageData(
      img: unknown,
      dx: number,
      dy: number,
      dirtyX?: number,
      dirtyY?: number,
      dirtyWidth?: number,
      dirtyHeight?: number,
    ) {
      if (!isImageDataValue(img)) {
        throw new TypeError("putImageData: argument is not an ImageData");
      }
      let x0 = checkedLong(dx, "dx");
      let y0 = checkedLong(dy, "dy");
      const iw = img.width;
      const ih = img.height;
      let srcX = 0;
      let srcY = 0;
      let srcW = iw;
      let srcH = ih;
      if (
        dirtyX !== undefined ||
        dirtyY !== undefined ||
        dirtyWidth !== undefined ||
        dirtyHeight !== undefined
      ) {
        if (
          dirtyX === undefined ||
          dirtyY === undefined ||
          dirtyWidth === undefined ||
          dirtyHeight === undefined
        ) {
          throw new TypeError("putImageData: dirty rectangle requires four arguments");
        }
        let dX = checkedLong(dirtyX, "dirtyX");
        let dY = checkedLong(dirtyY, "dirtyY");
        let dW = checkedLong(dirtyWidth, "dirtyWidth");
        let dH = checkedLong(dirtyHeight, "dirtyHeight");
        if (dW < 0) {
          dX += dW;
          dW = -dW;
        }
        if (dH < 0) {
          dY += dH;
          dH = -dH;
        }
        if (dW === 0 || dH === 0) return;
        if (dX < 0) {
          dW += dX;
          dX = 0;
        }
        if (dY < 0) {
          dH += dY;
          dY = 0;
        }
        if (dW <= 0 || dH <= 0 || dX >= iw || dY >= ih) return;
        if (dX + dW > iw) dW = iw - dX;
        if (dY + dH > ih) dH = ih - dY;
        srcX = dX;
        srcY = dY;
        srcW = dW;
        srcH = dH;
        x0 += dX;
        y0 += dY;
      }
      const cropped = srcX !== 0 || srcY !== 0 || srcW !== iw || srcH !== ih;
      // A float16 ImageData is widened to the unorm8 surface before cropping.
      const source = imageDataBytes(img);
      const data = cropped
        ? cropBitmapPixels({ width: iw, height: ih, data: source }, srcX, srcY, srcW, srcH)
        : source;
      if (x0 === 0 && y0 === 0 && srcW === curW() && srcH === curH()) {
        if (!isLive()) {
          dbg.last = "stale";
          return;
        }
        ensureSize();
        if (q.length > 0) {
          flushOps(true);
        }
        const byteLength = srcW * srcH * 4;
        if (data.length === byteLength) {
          if (putStaging?.length !== byteLength) putStaging = new Uint8ClampedArray(byteLength);
          putStaging.set(data);
          pendingFullPut = { w: srcW, h: srcH, data: putStaging };
        } else {
          pendingFullPut = { w: srcW, h: srcH, data: data.slice(0, byteLength) };
        }
        schedulePush();
        return;
      }
      if (!isLive()) {
        dbg.last = "stale";
        return;
      }
      ensureSize();
      flushOps(true);
      try {
        const bytes = new Uint8Array(data.buffer, data.byteOffset, srcW * srcH * 4);
        dom.canvasPutImageData(canvas._id, x0, y0, srcW, srcH, bytes);
      } catch (e) {
        dbg.last = "put threw: " + errorMessage(e);
      }
      schedulePush();
    },

    getImageData(sx: number, sy: number, sw: number, sh: number, ...rest: unknown[]) {
      const fx = Number(sx);
      const fy = Number(sy);
      const fw = Number(sw);
      const fh = Number(sh);
      if (!allFinite([fx, fy, fw, fh])) {
        throw new TypeError("getImageData: arguments must be finite");
      }
      let x = Math.trunc(fx);
      let y = Math.trunc(fy);
      let w = Math.trunc(fw);
      let h = Math.trunc(fh);
      // Negative sizes flip the origin; the result is still top-to-bottom,
      // left-to-right.
      if (w < 0) {
        x += w;
        w = -w;
      }
      if (h < 0) {
        y += h;
        h = -h;
      }
      if (w === 0 || h === 0) throw domExc("zero-size", "IndexSizeError");
      if (w * h > MAX_IMAGE_DATA_PIXELS) {
        throw new TypeError("getImageData: size exceeds the supported range");
      }
      // The pixel format decides the returned array representation; the
      // surface itself is always unorm8 sRGB.
      const float16 =
        imageDataPixelFormat(rest[0]) === "rgba-float16" ? makeFloat16ImageData(w, h) : null;
      if (!isLive()) return float16 ?? makeImageData(w, h);
      flushOps(true);
      try {
        if (!dom.canvasIsOriginClean(canvas._id)) {
          throw domExc("The canvas has been tainted by cross-origin data.", "SecurityError");
        }
      } catch (e) {
        if (e != null && Reflect.get(Object(e), "name") === "SecurityError") throw e;
        // Bridge failure — fall through to the (fail-closed)
        // wasm read; if the surface is tainted the pixels
        // still won't leak.
      }
      const out = float16 ?? makeImageData(w, h);
      try {
        const bytes: Uint8Array = dom.canvasGetImageData(canvas._id, x | 0, y | 0, w, h);
        if (bytes && bytes.length === w * h * 4) {
          const data = out.data;
          if (data instanceof Uint8ClampedArray) {
            data.set(bytes);
          } else {
            // The surface stores unorm8 sRGB; float16 components are 0..1.
            const count = Math.min(data.length, bytes.length);
            for (let i = 0; i < count; i++) data[i] = bytes[i] / 255;
          }
        }
      } catch (e) {
        dbg.last = "get threw: " + errorMessage(e);
      }
      return out;
    },

    __ksFlushForRead() {
      flushOps(true);
    },

    __ksConnectedPush() {
      pushNow();
    },
  };

  return ctx;
}

// ---- ImageBitmap ---------------------------------------------------------

type BitmapPixels = { width: number; height: number; data: Uint8ClampedArray };

type CanvasElementLike = {
  readonly _id: number;
  width: number;
  height: number;
  getContext(contextType: "2d"): Idl.RenderingContext | null;
};

type ImageElementLike = {
  readonly _id: number;
  readonly complete: boolean;
  readonly naturalWidth: number;
  readonly naturalHeight: number;
  decode(): Promise<void>;
  setAttribute(name: string, value: string): void;
};

type BlobLike = {
  readonly type: string;
  readonly size: number;
  arrayBuffer(): Promise<ArrayBuffer>;
};

type ImageBitmapState = {
  width: number;
  height: number;
  data: Uint8ClampedArray | null;
  canvas: CanvasElementLike | null;
};

const IMAGE_BITMAP_TOKEN = Symbol("kitesurfImageBitmap");
const bitmapStates = new WeakMap<ImageBitmapImpl, ImageBitmapState>();

export class ImageBitmapImpl implements Idl.ImageBitmap {
  constructor(
    token: symbol | undefined = undefined,
    width?: number,
    height?: number,
    data?: Uint8ClampedArray,
  ) {
    if (token !== IMAGE_BITMAP_TOKEN || width === undefined || height === undefined || !data) {
      throw new TypeError("Illegal constructor");
    }
    bitmapStates.set(this, { width, height, data, canvas: null });
  }
  get width(): number {
    const state = bitmapStates.get(this);
    return state && state.data ? state.width : 0;
  }
  get height(): number {
    const state = bitmapStates.get(this);
    return state && state.data ? state.height : 0;
  }
  get [Symbol.toStringTag](): string {
    return "ImageBitmap";
  }
  close(): void {
    const state = bitmapStates.get(this);
    if (!state || !state.data) return;
    state.data = null;
    const canvas = state.canvas;
    state.canvas = null;
    if (canvas) {
      try {
        dom.clearCanvasPixels(canvas._id);
      } catch {}
    }
  }
}

Object.defineProperty(ImageBitmapImpl, "name", { value: "ImageBitmap", configurable: true });
for (const key of ["width", "height", "close"] as const) {
  const desc = Object.getOwnPropertyDescriptor(ImageBitmapImpl.prototype, key);
  if (desc) Object.defineProperty(ImageBitmapImpl.prototype, key, { ...desc, enumerable: true });
}

function isCanvasElementLike(value: unknown): value is CanvasElementLike {
  if (typeof value !== "object" || value === null) return false;
  return (
    typeof Reflect.get(value, "_id") === "number" &&
    typeof Reflect.get(value, "width") === "number" &&
    typeof Reflect.get(value, "height") === "number" &&
    typeof Reflect.get(value, "getContext") === "function"
  );
}

function isImageElementLike(value: unknown): value is ImageElementLike {
  if (typeof value !== "object" || value === null) return false;
  return (
    typeof Reflect.get(value, "_id") === "number" &&
    typeof Reflect.get(value, "complete") === "boolean" &&
    typeof Reflect.get(value, "naturalWidth") === "number" &&
    typeof Reflect.get(value, "naturalHeight") === "number" &&
    typeof Reflect.get(value, "decode") === "function" &&
    typeof Reflect.get(value, "setAttribute") === "function"
  );
}

function isBlobLike(value: unknown): value is BlobLike {
  if (typeof value !== "object" || value === null) return false;
  const BlobCtor = ksGlobal.Blob;
  if (typeof BlobCtor === "function" && value instanceof BlobCtor) return true;
  return (
    typeof Reflect.get(value, "arrayBuffer") === "function" &&
    typeof Reflect.get(value, "type") === "string" &&
    typeof Reflect.get(value, "size") === "number"
  );
}

function makeTempCanvas(
  width: number,
  height: number,
): { canvas: CanvasElementLike; ctx: Idl.RenderingContext } | null {
  const doc = ksGlobal.document;
  if (!doc) return null;
  const element: unknown = doc.createElement("canvas");
  if (!isCanvasElementLike(element)) return null;
  element.width = width;
  element.height = height;
  const ctx = element.getContext("2d");
  return ctx ? { canvas: element, ctx } : null;
}

function readCanvasPixels(ctx: Idl.RenderingContext, width: number, height: number): BitmapPixels {
  if (!isRecord(ctx)) throw domExc("cannot read canvas pixels", "InvalidStateError");
  const get = Reflect.get(ctx, "getImageData");
  if (typeof get !== "function") throw domExc("cannot read canvas pixels", "InvalidStateError");
  const imageData: unknown = Reflect.apply(get, ctx, [0, 0, width, height]);
  if (!isRecord(imageData)) throw domExc("cannot read canvas pixels", "InvalidStateError");
  const data = Reflect.get(imageData, "data");
  if (!(data instanceof Uint8ClampedArray)) {
    throw domExc("cannot read canvas pixels", "InvalidStateError");
  }
  // getImageData already returns a fresh buffer of the requested size, so only
  // an unexpected length needs the defensive copy.
  const expected = width * height * 4;
  return { width, height, data: data.length === expected ? data : new Uint8ClampedArray(data) };
}

// A pattern captures its source pixels when it is created, so a later <img>
// src change or canvas mutation cannot repaint it. The copy is a hidden canvas
// because the renderer samples canvas sources by node id.
function snapshotPatternSource(
  source: CanvasImageSource,
  image: object,
): { src: CanvasImageSource; canvas: CanvasElementLike } | null {
  let width: number;
  let height: number;
  if (source.kind === "canvas") {
    width = Math.trunc(Number(Reflect.get(image, "width")));
    height = Math.trunc(Number(Reflect.get(image, "height")));
  } else if (source.kind === "img") {
    width = Math.trunc(Number(Reflect.get(image, "naturalWidth")));
    height = Math.trunc(Number(Reflect.get(image, "naturalHeight")));
  } else {
    return null;
  }
  if (
    !(width > 0) ||
    !(height > 0) ||
    width > MAX_PATTERN_SNAPSHOT_DIM ||
    height > MAX_PATTERN_SNAPSHOT_DIM
  ) {
    return null;
  }
  const temp = makeTempCanvas(width, height);
  if (!temp || !isRecord(temp.ctx)) return null;
  const draw = Reflect.get(temp.ctx, "drawImage");
  if (typeof draw !== "function") return null;
  try {
    Reflect.apply(draw, temp.ctx, [image, 0, 0]);
  } catch {
    return null;
  }
  const flush = Reflect.get(temp.ctx, "__ksFlushForRead");
  if (typeof flush === "function") {
    try {
      Reflect.apply(flush, temp.ctx, []);
    } catch {}
  }
  return { src: { id: temp.canvas._id, kind: "canvas" }, canvas: temp.canvas };
}

function pixelsFromCanvas(canvas: CanvasElementLike): BitmapPixels {
  const width = Math.trunc(Number(canvas.width));
  const height = Math.trunc(Number(canvas.height));
  if (!(width > 0) || !(height > 0)) {
    throw domExc("canvas has no pixels", "InvalidStateError");
  }
  const ctx = canvas.getContext("2d");
  if (!ctx) throw domExc("canvas has no 2d context", "InvalidStateError");
  return readCanvasPixels(ctx, width, height);
}

function pixelsFromImage(image: ImageElementLike): BitmapPixels {
  const width = Number(image.naturalWidth);
  const height = Number(image.naturalHeight);
  if (!(width > 0) || !(height > 0)) {
    throw domExc("image is not decoded", "InvalidStateError");
  }
  const temp = makeTempCanvas(width, height);
  if (!temp || !isRecord(temp.ctx)) {
    throw domExc("cannot allocate image pixels", "InvalidStateError");
  }
  try {
    const draw = Reflect.get(temp.ctx, "drawImage");
    if (typeof draw !== "function") throw domExc("cannot draw image", "InvalidStateError");
    Reflect.apply(draw, temp.ctx, [image, 0, 0]);
    return readCanvasPixels(temp.ctx, width, height);
  } finally {
    // getImageData owns a copy. Release the full-size surface before resizing the bitmap.
    dom.clearCanvasPixels(temp.canvas._id);
  }
}

function base64FromBytes(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += Reflect.apply(String.fromCharCode, null, bytes.subarray(i, i + 0x8000));
  }
  return ksGlobal.btoa(binary);
}

async function pixelsFromBlob(blob: BlobLike): Promise<BitmapPixels> {
  const bytes = new Uint8Array(await blob.arrayBuffer());
  if (bytes.length === 0) throw domExc("blob has no image data", "InvalidStateError");
  const doc = ksGlobal.document;
  if (!doc) throw domExc("no document to decode the blob", "InvalidStateError");
  const type = blob.type ? blob.type : "image/png";
  const url = "data:" + type + ";base64," + base64FromBytes(bytes);
  const element: unknown = doc.createElement("img");
  if (!isImageElementLike(element)) {
    throw domExc("cannot decode blob", "InvalidStateError");
  }
  // The shim delivers data: URLs to detached images, so the bitmap never
  // perturbs the page's DOM or layout.
  element.setAttribute("src", url);
  try {
    await element.decode();
    return pixelsFromImage(element);
  } catch (error) {
    if (error instanceof Error && error.name === "SecurityError") throw error;
    throw domExc("cannot decode blob", "InvalidStateError");
  }
}

async function sourcePixels(source: unknown): Promise<BitmapPixels> {
  if (source instanceof ImageBitmapImpl) {
    const state = bitmapStates.get(source);
    if (!state || !state.data) throw domExc("ImageBitmap is closed", "InvalidStateError");
    return {
      width: state.width,
      height: state.height,
      data: new Uint8ClampedArray(state.data),
    };
  }
  if (isImageDataValue(source)) {
    return {
      width: source.width,
      height: source.height,
      // Copy: the bitmap must not alias the caller's buffer.
      data: new Uint8ClampedArray(imageDataBytes(source)),
    };
  }
  if (isCanvasElementLike(source)) return pixelsFromCanvas(source);
  if (isImageElementLike(source)) {
    if (!source.complete) throw domExc("image is not decoded", "InvalidStateError");
    return pixelsFromImage(source);
  }
  if (isBlobLike(source)) return pixelsFromBlob(source);
  throw new TypeError("createImageBitmap: source is not an ImageBitmapSource");
}

function bitmapLong(value: unknown): number {
  if (typeof value === "bigint") {
    throw new TypeError("createImageBitmap: crop values must be numbers");
  }
  const n = Number(value);
  if (!Number.isFinite(n)) return 0;
  return n | 0;
}

function bitmapResizeDimension(value: unknown): number {
  const n = Number(value) >>> 0;
  if (n === 0) throw domExc("resize dimension is zero", "InvalidStateError");
  return n;
}

function cropBitmapPixels(
  source: BitmapPixels,
  sx: number,
  sy: number,
  sw: number,
  sh: number,
): Uint8ClampedArray {
  const out = new Uint8ClampedArray(sw * sh * 4);
  const x0 = Math.max(0, sx);
  const y0 = Math.max(0, sy);
  const x1 = Math.min(source.width, sx + sw);
  const y1 = Math.min(source.height, sy + sh);
  const copyW = x1 - x0;
  const copyH = y1 - y0;
  if (copyW <= 0 || copyH <= 0) return out;
  const dstX = x0 - sx;
  const dstY = y0 - sy;
  for (let row = 0; row < copyH; row++) {
    const src = ((y0 + row) * source.width + x0) * 4;
    const dst = ((dstY + row) * sw + dstX) * 4;
    out.set(source.data.subarray(src, src + copyW * 4), dst);
  }
  return out;
}

function resizeBitmapPixels(
  data: Uint8ClampedArray,
  width: number,
  height: number,
  outWidth: number,
  outHeight: number,
): Uint8ClampedArray {
  if (width === outWidth && height === outHeight) return data;
  const out = new Uint8ClampedArray(outWidth * outHeight * 4);
  for (let y = 0; y < outHeight; y++) {
    const sy = Math.min(height - 1, Math.floor((y * height) / outHeight));
    for (let x = 0; x < outWidth; x++) {
      const sx = Math.min(width - 1, Math.floor((x * width) / outWidth));
      const src = (sy * width + sx) * 4;
      const dst = (y * outWidth + x) * 4;
      out[dst] = data[src];
      out[dst + 1] = data[src + 1];
      out[dst + 2] = data[src + 2];
      out[dst + 3] = data[src + 3];
    }
  }
  return out;
}

export async function createImageBitmap(
  source: unknown,
  ...args: unknown[]
): Promise<ImageBitmapImpl> {
  let options: unknown;
  let crop: { sx: number; sy: number; sw: number; sh: number } | null = null;
  if (args.length === 1) {
    options = args[0];
  } else if (args.length >= 4) {
    crop = {
      sx: bitmapLong(args[0]),
      sy: bitmapLong(args[1]),
      sw: bitmapLong(args[2]),
      sh: bitmapLong(args[3]),
    };
    if (args.length >= 5) options = args[4];
  } else if (args.length !== 0) {
    throw new TypeError("createImageBitmap: invalid arguments");
  }

  const pixels = await sourcePixels(source);
  let sx = 0;
  let sy = 0;
  let width = pixels.width;
  let height = pixels.height;
  if (crop) {
    sx = crop.sx;
    sy = crop.sy;
    let sw = crop.sw;
    let sh = crop.sh;
    if (sw === 0 || sh === 0) {
      throw new RangeError("createImageBitmap: crop dimensions are zero");
    }
    // HTML rejects a zero extent first, then normalizes a negative one by
    // moving the origin back by that extent.
    if (sw < 0) {
      sx += sw;
      sw = -sw;
    }
    if (sh < 0) {
      sy += sh;
      sh = -sh;
    }
    width = sw;
    height = sh;
  }
  if (width * height > MAX_IMAGE_DATA_PIXELS) {
    throw domExc("ImageBitmap is too large", "InvalidStateError");
  }
  let data = crop ? cropBitmapPixels(pixels, sx, sy, width, height) : pixels.data;

  if (isRecord(options)) {
    const resizeWidth = Reflect.get(options, "resizeWidth");
    const resizeHeight = Reflect.get(options, "resizeHeight");
    const outWidth = resizeWidth === undefined ? width : bitmapResizeDimension(resizeWidth);
    const outHeight = resizeHeight === undefined ? height : bitmapResizeDimension(resizeHeight);
    if (outWidth * outHeight > MAX_IMAGE_DATA_PIXELS) {
      throw domExc("ImageBitmap is too large", "InvalidStateError");
    }
    data = resizeBitmapPixels(data, width, height, outWidth, outHeight);
    width = outWidth;
    height = outHeight;
  }

  return new ImageBitmapImpl(IMAGE_BITMAP_TOKEN, width, height, data);
}

// Queue materialization: pixels become a hidden canvas once, then drawImage
// and createPattern use it as a canvas source.
function materializeBitmap(bitmap: ImageBitmapImpl): CanvasImageSource | null {
  const state = bitmapStates.get(bitmap);
  if (!state || !state.data) throw domExc("ImageBitmap is closed", "InvalidStateError");
  if (state.canvas) return { id: state.canvas._id, kind: "canvas" };
  const temp = makeTempCanvas(state.width, state.height);
  if (!temp || !isRecord(temp.ctx)) return null;
  const put = Reflect.get(temp.ctx, "putImageData");
  if (typeof put !== "function") return null;
  const imageData = makeImageData(state.width, state.height, state.data);
  Reflect.apply(put, temp.ctx, [imageData, 0, 0]);
  const flush = Reflect.get(temp.ctx, "__ksFlushForRead");
  if (typeof flush === "function") Reflect.apply(flush, temp.ctx, []);
  state.canvas = temp.canvas;
  return { id: temp.canvas._id, kind: "canvas" };
}

// The page realm gets these before installGlobals' IDL stubs run, so the stub
// ImageBitmap never replaces the real one.
if (typeof ksGlobalByKey.ImageBitmap === "undefined") {
  ksGlobalByKey.ImageBitmap = ImageBitmapImpl;
}
if (typeof ksGlobalByKey.createImageBitmap === "undefined") {
  ksGlobalByKey.createImageBitmap = createImageBitmap;
}

(function installContextForwarders(): void {
  const proto = CanvasRenderingContext2DImpl.prototype;
  const template = buildContextImpl({ _id: -1 });
  for (const key of Object.getOwnPropertyNames(template)) {
    const d = Object.getOwnPropertyDescriptor(template, key);
    if (!d) continue;
    const enumerable = !key.startsWith("__ks");
    if (typeof d.value === "function") {
      const forward = named(
        function (this: unknown) {
          const impl = implOf(this);
          const member = impl[key];
          if (typeof member !== "function") throw new TypeError("Illegal invocation");
          // eslint-disable-next-line prefer-rest-params
          return Reflect.apply(member, impl, arguments);
        },
        key,
        d.value.length,
      );
      Object.defineProperty(proto, key, {
        value: forward,
        writable: true,
        enumerable,
        configurable: true,
      });
    } else {
      const get = named(
        function (this: unknown) {
          return implOf(this)[key];
        },
        `get ${key}`,
        0,
      );
      const set = d.set
        ? named(
            function (this: unknown, value: unknown) {
              implOf(this)[key] = value;
            },
            `set ${key}`,
            1,
          )
        : undefined;
      Object.defineProperty(proto, key, { get, set, enumerable, configurable: true });
    }
  }
})();
