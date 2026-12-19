// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Bundle this sibling once so PageScript and the separate DOM shim share its state.

import type { UpstreamMessage } from "@kitesurf/jsrpc-types/page-script";

export const DEFAULT_VIEWPORT_WIDTH_PX = 1280;
export const DEFAULT_VIEWPORT_HEIGHT_PX = 720;

export type UpstreamSender = (message: UpstreamMessage) => void;

export interface IframePost {
  body: string;
  contentType: string;
}

export interface BundleDiag {
  entered: boolean;
  exited: boolean;
  bodyChars: number;
  entryDom: unknown;
  exitDom: unknown;
}

export interface KitesurfInternalState {
  mutationSeq: number;

  attrSeq: number;
  childSeq: number;

  treeSeq: number;

  lastMutationAt: number;

  paintNeutralSeq: number;

  damageNodes: Set<number>;

  layoutDirtySinceRecord: boolean;

  pendingCanvasPushes: Set<() => void>;

  lastRecordSeq: number;

  styleSheetsDirty: boolean;

  documentReopened: boolean;

  setCurrentScript:
    | ((
        src: string | null | undefined,
        domIndex?: number,
        bodyKey?: string,
        rawSrc?: string,
        nodeId?: number,
      ) => void)
    | null;
  currentScriptSrc: string | undefined;
  currentScriptRawSrc?: string | undefined;
  currentScriptDomIndex?: number | undefined;
  currentScriptBodyKey?: string | undefined;
  currentScriptNodeId?: number | undefined;

  endClassicScript: (() => Promise<void>) | null;
  // Reports a caught script error to the Runtime.exceptionThrown buffer. The classic bundle
  // catches per script, so this is the only signal a pageerror listener gets.
  pushException:
    | ((err: unknown, opts: { scriptId: string; url: string; text?: string }) => void)
    | null;
  // Fires load (ok) or error at a parser-inserted external classic script. domIndex is its
  // ordinal among the document's <script> elements; rawSrc and src check the match.
  parserScriptLifecycle:
    | ((domIndex: number, rawSrc: string, src: string, ok: boolean) => Promise<void>)
    | null;

  bundleDiag: BundleDiag | null;

  afterIframeInsert: ((iframeEl: unknown) => void) | null;
  afterIframeRemove: ((iframeEl: unknown) => void) | null;

  afterScriptInsert: ((info: unknown) => void) | null;

  afterIframeSrcChange: ((iframeEl: unknown) => void) | null;

  // Starts a <track> load when the element joins the document; installed by dom-shim.
  afterTrackInsert: ((trackEl: unknown) => void) | null;

  // Fetches a <track> resource's text; installed by page-script.
  fetchTextTrack: ((url: string) => Promise<string | null>) | null;

  navigateIframe: ((iframeEl: unknown, url: string, post?: IframePost) => void) | null;

  markNative: ((fn: unknown, name: string) => void) | null;

  markNativeSource: ((fn: unknown) => void) | null;

  markRenamed: ((fn: unknown, internal: string, name: string) => void) | null;

  viewportW: number;
  viewportH: number;

  dispatchingUserEvent: boolean;

  pendingSubmitNav: {
    url: string;
    postData?: string;
    postContentType?: string;
  } | null;

  frameContext: { parentOrigin: string } | null;
}

// Screencast and scene-stream loops track their own last-delivered sequence.
const paintWakeAfterSeq = new Map<"screencast" | "scene", number>();

// A null threshold disarms only this consumer.
export function armPaintWake(
  afterSeq: number | null,
  consumer: "screencast" | "scene" = "screencast",
): void {
  if (afterSeq === null) paintWakeAfterSeq.delete(consumer);
  else paintWakeAfterSeq.set(consumer, afterSeq);
}

export function notePaintWake(): void {
  // One paintDirty event wakes every armed consumer, so consume all thresholds together.
  if (paintWakeAfterSeq.size === 0) return;
  paintWakeAfterSeq.clear();
  sendUpstreamEvent({ event: "kitesurf.paintDirty", params: {} });
}

// No prototype: page script can put a setter on Object.prototype, and a write to a field that
// is not an own property yet would call it with this record as its receiver.
export function createInternalState(): KitesurfInternalState {
  let mutationSeq = 0;
  const state: KitesurfInternalState = {
    attrSeq: 0,
    childSeq: 0,
    treeSeq: 0,
    get mutationSeq() {
      return mutationSeq;
    },
    set mutationSeq(v: number) {
      mutationSeq = v;
      for (const afterSeq of paintWakeAfterSeq.values()) {
        if (v > afterSeq) {
          notePaintWake();
          break;
        }
      }
    },
    lastMutationAt: 0,
    paintNeutralSeq: 0,
    damageNodes: new Set<number>(),
    layoutDirtySinceRecord: false,
    pendingCanvasPushes: new Set(),
    lastRecordSeq: -1,
    styleSheetsDirty: false,
    documentReopened: false,
    setCurrentScript: null,
    currentScriptSrc: undefined,
    endClassicScript: null,
    pushException: null,
    parserScriptLifecycle: null,
    bundleDiag: null,
    afterIframeInsert: null,
    afterIframeRemove: null,
    afterScriptInsert: null,
    afterIframeSrcChange: null,
    afterTrackInsert: null,
    fetchTextTrack: null,
    navigateIframe: null,
    markNative: null,
    markNativeSource: null,
    markRenamed: null,
    viewportW: DEFAULT_VIEWPORT_WIDTH_PX,
    viewportH: DEFAULT_VIEWPORT_HEIGHT_PX,
    dispatchingUserEvent: false,
    pendingSubmitNav: null,
    frameContext: null,
  };
  return Object.setPrototypeOf(state, null);
}

// A duplicated RPC callback owned and cleared by the retained session. Module-private: the
// shared state record is reachable from page source scope, so it must not hold the sender.
let upstreamSender: UpstreamSender | null = null;

export function sendUpstreamEvent(message: UpstreamMessage): void {
  const sender = upstreamSender;
  if (!sender) return;
  try {
    sender(message);
  } catch {
    // The duplicated session callback may already be disposed during teardown.
  }
}

export function registerUpstreamSender(sender: UpstreamSender): void {
  upstreamSender = sender;
}

export function clearUpstreamSender(): void {
  upstreamSender = null;
}

const _state: KitesurfInternalState = createInternalState();

export interface FontLoadRequest {
  families: string[];
  italic: boolean;
  weight: number;
  text: string;
}

// The hooks dom-shim, page-script and the wasm core call each other through. Declared beside the
// record so both packages type it the same way without importing each other; dom-shim objects are
// `object` here for the same reason as BundleDiag's `unknown`. All optional: each side installs
// its hooks when it loads, and a bare WPT harness never installs page-script's.
export interface KitesurfInternals {
  // Installed by page-script for dom-shim. True while a CDP client has the DOM domain enabled;
  // record.ts and element.ts then queue DOM.* mutation events.
  cdpDomActive?: boolean;
  // Terminal cell size in CSS px, set for TTY targets so wheel scrolls move by whole cells.
  ttyCellWidth?: number;
  ttyCellHeight?: number;
  // Trace parent of the current RPC (the `tp` envelope field).
  traceParent?: string;
  // The highest parent clock sample, in epoch ms. Date.now() can freeze within a turn, so
  // animation time floors to this; the wasm core reads it too.
  clockFloorMs?: number;
  // The running animation frame's timestamp, in epoch ms, until the frame's task ends.
  // Document timelines read it so they agree with the rAF callbacks' timestamp.
  animationFrameTimeMs?: number;
  // Epoch ms that performance.now() counts from, set when the performance timeline installs.
  // rAF callbacks and document timelines subtract it so all three share one clock.
  pageTimeOriginMs?: number;
  // Called after a node's child list is replaced. dom-shim rebuilds the document's adopted
  // stylesheet mirrors when the replaced node was <body> or the root element.
  documentChildrenReplaced?: (node: unknown) => void;
  documentRootChildrenChanged?: (node: unknown, removed?: unknown) => void;
  jsSpanEnter?: (op: string, bytes: number, detail: string) => number;
  jsSpanExit?: (slot: number) => void;
  // In lazy font mode, upgrades to the full fonts so text shaped outside layout (canvas, SVG)
  // gets outlines. Null when nothing is pending.
  demandFontOutlines?: () => Promise<void> | null;
  // document.fonts.ready and .status read these. `load()` passes the parsed request so only
  // matching declared faces are fetched.
  fontsReady?: (loadRequest?: FontLoadRequest) => Promise<void>;
  fontsInflightCount?: () => number;
  fontStarted?: (face: object, load: Promise<unknown>) => void;
  // Registers deferred fonts for canvas measureText. False while bytes are still in flight.
  demandDeferredFonts?: () => boolean;
  // Custom-element registry hooks; page-script owns the registry.
  notifyConnected?: (root: object) => void;
  upgradeCustomElement?: (element: object, tagName: string) => void;
  upgradeParsedCustomElements?: (nodeIds: readonly number[]) => void;
  customElementObservesAttribute?: (element: object, name: string) => boolean;
  notifyCustomElementAttributeChanged?: (
    element: object,
    name: string,
    oldValue: string | null,
    newValue: string | null,
    namespace: string | null,
  ) => void;

  // Installed by dom-shim for page-script. createElementNoUpgrade mints a wrapper with no
  // custom-element upgrade, for page-script's HTMLElement constructor.
  createElementNoUpgrade?: (tag: string) => unknown;
  inScriptlessDocument?: (node: { _id: number }) => boolean;
  reportException?: (thrown: unknown) => void;
  // The form behind a form's page-facing proxy, whose members no named control overrides.
  formBehindProxy?: <T extends object>(form: T) => T;
  scrollByWheel?: (hitNodeId: number, dx: number, dy: number) => boolean;
  toggleSelectDropdown?: (select: unknown) => boolean;

  // Installed by page-script for the wasm core (core/src/js/internals.rs). Close a small V8
  // function over a boa trampoline shim and its pin handle(s), so a crossing costs no closure.
  wrapBoaFunction?: (call: Function, construct: Function, handle: number) => Function;
  // The wrapper forwards its own `this` as the trampoline's fourth argument.
  wrapBoaMethod?: (call: Function, fnHandle: number, receiverHandle: number) => Function;
  // Single-crossing V8 value classification and fixed-arity call helpers for boa_bridge.rs.
  bridgeHelper?: {
    kind(v: unknown): number;
    num(v: unknown): number;
    call0(fn: Function, thisArg: unknown): unknown;
    call1(fn: Function, thisArg: unknown, a0: unknown): unknown;
    call2(fn: Function, thisArg: unknown, a0: unknown, a1: unknown): unknown;
    call3(fn: Function, thisArg: unknown, a0: unknown, a1: unknown, a2: unknown): unknown;
    // Unboxed WeakMap<object, number> read: -1 for a miss, so the value crosses as a raw f64
    // instead of a boxed number the wasm glue has to unbox.
    wmGet(map: WeakMap<object, number>, key: object): number;
    // The matching write: the number crosses as a raw f64 argument, so a store allocates no
    // boxed value and returns no second externref for the map.
    wmSet(map: WeakMap<object, number>, key: object, val: number): void;
  };
  // A baked module's V8 namespace, so boa reuses it instead of fetching. A JSON request only
  // resolves a record the navigate baked as JSON; anything else falls through to the gate.
  nativeImport?: (url: unknown, type?: unknown) => Promise<unknown>;
  // A module body for boa's fetch-and-interpret path, through the script gate. Source text is
  // parsed by boa; a JSON module's namespace is wrapped as a synthetic module, so the page realm
  // parses its data and boa never holds it as an object graph. The referrer is the importing
  // module's URL, or the page's for an entry import.
  fetchModuleSource?: (
    url: unknown,
    referrer?: unknown,
    type?: unknown,
  ) => Promise<string | object>;
  // Run due page timers while boa awaits; returns how many ran. Installed read-only.
  readonly pumpDueTimers?: (deadlineMs?: number) => number;
  // Ms until the next page timer is due, or Infinity.
  readonly nextTimerDelay?: () => number;

  // Set by tests, benches and the memprof build. domDebug is the live DomHandle, for e2e tests
  // that inspect wasm state directly; canvasPushMs overrides the canvas push backstop, in ms.
  domDebug?: unknown;
  canvasPushMs?: unknown;
  // Installed by the memprof recorder banner.
  memprofImports?: object;
  memprofDump?: () => string;
  memprofReset?: () => void;
}

// The one KitesurfInternals record, with no prototype, so a missing hook reads as undefined. The
// wasm and the e2e tests have no import, so it is also on globalThis under a registered symbol:
// non-enumerable and non-writable. Its fields stay writable for the tests that stub a hook.
const ksInternals: KitesurfInternals = Object.create(null);
Object.defineProperty(globalThis, Symbol.for("kitesurf.internals"), { value: ksInternals });

export function getInternals(): KitesurfInternals {
  return ksInternals;
}

export function getInternalState(): KitesurfInternalState {
  return _state;
}

export function takeDocumentReopened(): boolean {
  const v = _state.documentReopened;
  _state.documentReopened = false;
  return v;
}
