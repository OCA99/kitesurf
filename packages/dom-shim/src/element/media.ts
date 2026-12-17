// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Implements media-element state and events plus the TextTrack and WebVTT cue classes.

import type { WrapperInfo } from "../node-base.js";
import type * as Idl from "../idl/types.generated.js";
import { KsEventTarget } from "../node-base.js";
import { KsEvent } from "../events/event.js";
import { finalizeInterface, idlInterfaceMeta } from "../webidl.js";
import {
  createDocumentFragmentInternal,
  createTextNodeInternal,
  ksGlobalByKey,
  pageUrl,
} from "../state.js";
import { getInternalState } from "../internal-state.js";
import { parseWebVtt } from "../webvtt.js";
import {
  defineAttribute,
  defineReflectedEnumWithDefaults,
  defineReflectedString,
  defineReflectedBoolean,
  defineReflectedUnsignedLong,
  defineReflectedUrl,
  asciiLowercaseFast,
} from "./reflect.js";
import { Element, attributeChangeSteps } from "./element.js";
import { HTMLElement, checkInternalConstruct } from "./html-element.js";
import { HTMLTrackElement, HTMLSourceElement } from "./html-classes.js";

const INTERNAL_CONSTRUCT = Symbol("kitesurfTextTrackInternalConstruct");

// The time marches on steps, which maintain a track's active cue list, only run
// once playback or seeking clears the media element's show poster flag. Until
// then no cue is active.
// https://html.spec.whatwg.org/#show-poster-flag
const mediaPlaybackStarted = new WeakSet<object>();

type TextTrackMode = "disabled" | "hidden" | "showing";
type VttVertical = "" | "rl" | "lr";
type VttAlign = "start" | "center" | "end" | "left" | "right";
type VttLineAlign = "start" | "center" | "end";
type VttPositionAlign = "line-left" | "center" | "line-right" | "auto";

const TEXT_TRACK_KINDS: ReadonlySet<string> = new Set([
  "subtitles",
  "captions",
  "descriptions",
  "chapters",
  "metadata",
]);
function isTextTrackKind(value: string): value is Idl.TextTrackKind {
  return TEXT_TRACK_KINDS.has(value);
}

const VTT_VERTICAL_VALUES: ReadonlySet<string> = new Set(["", "rl", "lr"]);
const VTT_ALIGN_VALUES: ReadonlySet<string> = new Set(["start", "center", "end", "left", "right"]);
const VTT_LINE_ALIGN_VALUES: ReadonlySet<string> = new Set(["start", "center", "end"]);
const VTT_POSITION_ALIGN_VALUES: ReadonlySet<string> = new Set([
  "line-left",
  "center",
  "line-right",
  "auto",
]);

function optionalString(value: unknown, fallback: string): string {
  return value === undefined ? fallback : String(value);
}

function finiteNumber(value: unknown, member: string): number {
  const n = Number(value);
  if (!Number.isFinite(n)) throw new TypeError(`${member} must be a finite number.`);
  return n;
}

// endTime is an unrestricted double: +Infinity is valid, but NaN and negative
// Infinity throw.
// https://webidl.spec.whatwg.org/#idl-unrestricted-double
function endTimeNumber(value: unknown): number {
  const n = Number(value);
  if (Number.isNaN(n) || n === -Infinity) {
    throw new TypeError("endTime must not be NaN or negative Infinity.");
  }
  return n;
}

function enumString<T extends string>(
  value: unknown,
  allowed: ReadonlySet<string>,
  member: string,
): T {
  const s = String(value);
  if (!allowed.has(s)) throw new TypeError(`${member} is not a valid value.`);
  return s as T;
}

// Indexed collection getters must not create or overwrite entries. A Proxy set
// trap that returns false is silently ignored in sloppy mode and throws a
// TypeError in strict mode, which is the WebIDL indexed-setter behavior.
function isArrayIndex(property: string): boolean {
  return /^(?:0|[1-9]\d*)$/.test(property);
}

// The descriptor that answers `property` on `target`, walking the prototype
// chain. An accessor's value (an event-handler function) is not a method of the
// collection, so callers must not bind it to the proxy target.
function propertyDescriptorOf(
  target: object,
  property: PropertyKey,
): PropertyDescriptor | undefined {
  let current: object | null = target;
  while (current !== null) {
    const descriptor = Object.getOwnPropertyDescriptor(current, property);
    if (descriptor) return descriptor;
    current = Object.getPrototypeOf(current);
  }
  return undefined;
}

function indexedProxy<T extends object>(target: T, items: () => readonly unknown[]): T {
  return new Proxy(target, {
    get(t, property) {
      if (typeof property === "string" && isArrayIndex(property)) {
        const list = items();
        const index = Number(property);
        return index < list.length ? list[index] : undefined;
      }
      // Bind methods to the target so private fields and event-handler slots
      // see the receiver they were installed on, not the Proxy wrapper.
      const value: unknown = Reflect.get(t, property, t);
      if (typeof value !== "function" || property === "constructor") return value;
      const descriptor = propertyDescriptorOf(t, property);
      return descriptor && "value" in descriptor && descriptor.value === value
        ? value.bind(t)
        : value;
    },
    set(t, property, value) {
      if (typeof property === "string" && isArrayIndex(property)) return false;
      return Reflect.set(t, property, value, t);
    },
  });
}

type EventHandlerFunction = (event: Idl.Event) => void;

// Event-handler IDL attributes forward to addEventListener, so dispatchEvent
// and addEventListener/removeEventListener observe the same listener store.
function defineEventHandler(proto: object, name: string, eventType: string): void {
  const handlers = new WeakMap<object, EventHandlerFunction>();
  Object.defineProperty(proto, name, {
    configurable: true,
    enumerable: true,
    get(this: object): EventHandlerFunction | null {
      return handlers.get(this) ?? null;
    },
    set(this: object, value: unknown) {
      const previous = handlers.get(this);
      const next = typeof value === "function" ? (value as EventHandlerFunction) : null;
      if (previous) (this as KsEventTarget).removeEventListener(eventType, previous);
      if (next) {
        handlers.set(this, next);
        (this as KsEventTarget).addEventListener(eventType, next);
      } else {
        handlers.delete(this);
      }
    },
  });
}

class TextTrackCue extends KsEventTarget {
  declare onenter: Idl.EventHandler;
  declare onexit: Idl.EventHandler;
  #track: TextTrack | null = null;
  #id = "";
  #startTime: number;
  #endTime: number;
  #pauseOnExit = false;

  constructor(token: symbol, startTime: number, endTime: number) {
    super();
    if (token !== INTERNAL_CONSTRUCT) throw new TypeError("Illegal constructor");
    // startTime is a double and endTime an unrestricted double, so they convert differently.
    this.#startTime = finiteNumber(startTime, "startTime");
    this.#endTime = endTimeNumber(endTime);
  }

  get track(): TextTrack | null {
    return this.#track;
  }

  get id(): string {
    return this.#id;
  }
  set id(value: string) {
    this.#id = String(value);
  }

  get startTime(): number {
    return this.#startTime;
  }
  set startTime(value: number) {
    this.#startTime = finiteNumber(value, "startTime");
    this.#track?._invalidateSortedCues();
  }

  get endTime(): number {
    return this.#endTime;
  }
  set endTime(value: number) {
    this.#endTime = endTimeNumber(value);
    this.#track?._invalidateSortedCues();
  }

  get pauseOnExit(): boolean {
    return this.#pauseOnExit;
  }
  set pauseOnExit(value: boolean) {
    this.#pauseOnExit = Boolean(value);
  }

  _setTrack(track: TextTrack | null): void {
    this.#track = track;
  }
}

class VTTCue extends TextTrackCue {
  #text: string;
  #vertical: VttVertical = "";
  #snapToLines = true;
  #line: number | "auto" = "auto";
  #lineAlign: VttLineAlign = "start";
  #position: number | "auto" = "auto";
  #positionAlign: VttPositionAlign = "auto";
  #size = 100;
  #align: VttAlign = "center";

  constructor(startTime: number, endTime: number, text: string) {
    super(INTERNAL_CONSTRUCT, startTime, endTime);
    this.#text = String(text);
  }

  get text(): string {
    return this.#text;
  }
  set text(value: string) {
    this.#text = String(value);
  }

  get vertical(): VttVertical {
    return this.#vertical;
  }
  set vertical(value: VttVertical) {
    this.#vertical = enumString<VttVertical>(value, VTT_VERTICAL_VALUES, "vertical");
  }

  get snapToLines(): boolean {
    return this.#snapToLines;
  }
  set snapToLines(value: boolean) {
    this.#snapToLines = Boolean(value);
  }

  get line(): number | "auto" {
    return this.#line;
  }
  set line(value: number | "auto") {
    if (value === "auto") {
      this.#line = "auto";
      return;
    }
    this.#line = finiteNumber(value, "line");
  }

  get lineAlign(): VttLineAlign {
    return this.#lineAlign;
  }
  set lineAlign(value: VttLineAlign) {
    this.#lineAlign = enumString<VttLineAlign>(value, VTT_LINE_ALIGN_VALUES, "lineAlign");
  }

  get position(): number | "auto" {
    return this.#position;
  }
  set position(value: number | "auto") {
    if (value === "auto") {
      this.#position = "auto";
      return;
    }
    const n = finiteNumber(value, "position");
    if (n < 0 || n > 100) {
      throw new DOMException("position must be between 0 and 100.", "IndexSizeError");
    }
    this.#position = n;
  }

  get positionAlign(): VttPositionAlign {
    return this.#positionAlign;
  }
  set positionAlign(value: VttPositionAlign) {
    this.#positionAlign = enumString<VttPositionAlign>(
      value,
      VTT_POSITION_ALIGN_VALUES,
      "positionAlign",
    );
  }

  get size(): number {
    return this.#size;
  }
  set size(value: number) {
    const n = finiteNumber(value, "size");
    if (n < 0 || n > 100) {
      throw new DOMException("size must be between 0 and 100.", "IndexSizeError");
    }
    this.#size = n;
  }

  get align(): VttAlign {
    return this.#align;
  }
  set align(value: VttAlign) {
    this.#align = enumString<VttAlign>(value, VTT_ALIGN_VALUES, "align");
  }

  get region(): null {
    return null;
  }
  set region(_value: unknown) {
    /* The shim has no VTTRegion implementation. */
  }

  getCueAsHTML(): ReturnType<typeof createDocumentFragmentInternal> {
    const fragment = createDocumentFragmentInternal();
    fragment.appendChild(createTextNodeInternal(this.#text));
    return fragment;
  }
}

class TextTrackCueList {
  readonly [index: number]: TextTrackCue;
  #getCues: () => readonly TextTrackCue[];

  constructor(token: symbol, getCues: () => readonly TextTrackCue[]) {
    if (token !== INTERNAL_CONSTRUCT) throw new TypeError("Illegal constructor");
    this.#getCues = getCues;
  }

  get length(): number {
    return this.#getCues().length;
  }

  getCueById(id: string | null | undefined): TextTrackCue | null {
    if (id === null || id === undefined) return null;
    const key = String(id);
    if (key === "") return null;
    return this.#getCues().find((cue) => cue.id === key) ?? null;
  }

  [Symbol.iterator](): IterableIterator<TextTrackCue> {
    return this.#getCues()[Symbol.iterator]();
  }
}

function makeCueList(getCues: () => readonly TextTrackCue[]): TextTrackCueList {
  return indexedProxy(new TextTrackCueList(INTERNAL_CONSTRUCT, getCues), getCues);
}

interface CueEntry {
  readonly cue: TextTrackCue;
  readonly index: number;
}

// Text track cue order: start time ascending, end time descending, then
// insertion order.
function compareCueEntries(a: CueEntry, b: CueEntry): number {
  if (a.cue.startTime !== b.cue.startTime) return a.cue.startTime < b.cue.startTime ? -1 : 1;
  if (a.cue.endTime !== b.cue.endTime) return a.cue.endTime > b.cue.endTime ? -1 : 1;
  return a.index - b.index;
}

// The first default track of a media element sets that element's automatic text track mode.
const defaultModeMedia = new WeakSet<object>();

interface TextTrackInit {
  readonly kind: () => Idl.TextTrackKind;
  readonly label: () => string;
  readonly language: () => string;
  readonly id: () => string;
  readonly mode: TextTrackMode;
  readonly media: () => Element | null;
  /** The <track> element this track belongs to, when it came from markup. */
  readonly trackElement: Element | null;
}

class TextTrack extends KsEventTarget {
  declare oncuechange: Idl.EventHandler;
  #kind: () => Idl.TextTrackKind;
  #label: () => string;
  #language: () => string;
  #id: () => string;
  #mode: TextTrackMode;
  #modeExplicitlySet = false;
  #media: () => Element | null;
  #trackElement: Element | null;
  #cues: TextTrackCue[] = [];
  // Cue order is derived from live start/end times, so it is cached until a cue or its
  // times change instead of re-sorting on every length or index read.
  #sortedCache: TextTrackCue[] | null = null;
  #cuesList: TextTrackCueList | null = null;
  #activeCuesList: TextTrackCueList | null = null;

  constructor(token: symbol, init: TextTrackInit) {
    super();
    if (token !== INTERNAL_CONSTRUCT) throw new TypeError("Illegal constructor");
    this.#kind = init.kind;
    this.#label = init.label;
    this.#language = init.language;
    this.#id = init.id;
    this.#mode = init.mode;
    this.#media = init.media;
    this.#trackElement = init.trackElement;
  }

  get kind(): Idl.TextTrackKind {
    return this.#kind();
  }

  get label(): string {
    return this.#label();
  }

  get language(): string {
    return this.#language();
  }

  get id(): string {
    return this.#id();
  }

  get inBandMetadataTrackDispatchType(): string {
    return "";
  }

  get mode(): TextTrackMode {
    return this.#mode;
  }
  set mode(value: string) {
    const next = String(value);
    if (next === "disabled" || next === "hidden" || next === "showing") {
      const wasDisabled = this.#mode === "disabled";
      this.#mode = next;
      this.#modeExplicitlySet = true;
      // A disabled track has no resource; leaving that state is what starts the load.
      if (wasDisabled && next !== "disabled") this.#startLoadIfNeeded();
    }
  }

  // A track with the default attribute switches to showing (or hidden for chapters and
  // metadata) only after the element's tree position settles, unless script changed the mode
  // first. Only the first default track of a media element is honored.
  // https://html.spec.whatwg.org/#honor-user-preferences-for-automatic-text-track-selection
  _applyDefaultMode(): void {
    if (this.#modeExplicitlySet || this.#mode !== "disabled") return;
    const media = this.#media();
    if (media !== null) {
      if (defaultModeMedia.has(media)) return;
      defaultModeMedia.add(media);
    }
    const kind = this.#kind();
    this.#mode = kind === "chapters" || kind === "metadata" ? "hidden" : "showing";
    this.#startLoadIfNeeded();
  }

  #startLoadIfNeeded(): void {
    const element = this.#trackElement;
    if (element !== null) startTextTrackLoadIfNeeded(element);
  }

  get cues(): TextTrackCueList | null {
    if (this.#mode === "disabled") return null;
    if (this.#cuesList === null) this.#cuesList = makeCueList(() => this.#sortedCues());
    return this.#cuesList;
  }

  get activeCues(): TextTrackCueList | null {
    if (this.#mode === "disabled") return null;
    if (this.#activeCuesList === null) {
      this.#activeCuesList = makeCueList(() => this.#activeCues());
    }
    return this.#activeCuesList;
  }

  addCue(cue: TextTrackCue): void {
    if (!(cue instanceof TextTrackCue)) {
      throw new TypeError("addCue: argument is not a TextTrackCue.");
    }
    // https://html.spec.whatwg.org/#dom-texttrack-addcue: a cue already in this track is a
    // no-op, and a cue in another track is removed from that track's list first.
    const current = cue.track;
    if (current === this) return;
    if (current !== null) current._detachCue(cue);
    this.#cues.push(cue);
    this.#sortedCache = null;
    cue._setTrack(this);
  }

  removeCue(cue: TextTrackCue): void {
    if (!(cue instanceof TextTrackCue)) {
      throw new TypeError("removeCue: argument is not a TextTrackCue.");
    }
    const index = this.#cues.indexOf(cue);
    if (index < 0) {
      throw new DOMException("The cue is not in this text track.", "NotFoundError");
    }
    this.#cues.splice(index, 1);
    this.#sortedCache = null;
    cue._setTrack(null);
  }

  _detachCue(cue: TextTrackCue): void {
    const index = this.#cues.indexOf(cue);
    if (index >= 0) {
      this.#cues.splice(index, 1);
      this.#sortedCache = null;
    }
    cue._setTrack(null);
  }

  // Replaces the cues a loaded resource supplied, keeping each cue's track backlink.
  _replaceCues(cues: TextTrackCue[]): void {
    for (const cue of this.#cues) cue._setTrack(null);
    this.#cues = cues;
    this.#sortedCache = null;
    for (const cue of cues) cue._setTrack(this);
  }

  _invalidateSortedCues(): void {
    this.#sortedCache = null;
  }

  #sortedCues(): TextTrackCue[] {
    if (this.#sortedCache === null) {
      this.#sortedCache = this.#cues
        .map((cue, index) => ({ cue, index }))
        .sort(compareCueEntries)
        .map((entry) => entry.cue);
    }
    return this.#sortedCache;
  }

  #activeCues(): TextTrackCue[] {
    const media = this.#media();
    if (media === null || !mediaPlaybackStarted.has(media)) return [];
    const time = this.#currentTime();
    return this.#sortedCues().filter((cue) => cue.startTime <= time && time < cue.endTime);
  }

  #currentTime(): number {
    const media = this.#media();
    if (media === null) return 0;
    const value: unknown = Reflect.get(media, "currentTime");
    const time = typeof value === "number" ? value : Number(value);
    return Number.isFinite(time) ? time : 0;
  }
}

interface TrackEventInit extends Idl.EventInit {
  track?: unknown;
}

class TrackEvent extends KsEvent {
  readonly #track: TextTrack | null;

  constructor(type: string, init?: TrackEventInit | null) {
    super(type, init);
    const candidate = init?.track;
    this.#track = candidate instanceof TextTrack ? candidate : null;
  }

  get track(): TextTrack | null {
    return this.#track;
  }
}

class TextTrackList extends KsEventTarget {
  #media: Element;
  #added: TextTrack[] = [];
  // Script sees the indexed proxy, so its listener store and event target are that proxy.
  #eventTarget: KsEventTarget = this;

  constructor(token: symbol, media: Element) {
    super();
    if (token !== INTERNAL_CONSTRUCT) throw new TypeError("Illegal constructor");
    this.#media = media;
  }

  _bindEventTarget(target: KsEventTarget): void {
    this.#eventTarget = target;
  }

  addEventListener(...args: Parameters<KsEventTarget["addEventListener"]>): void {
    Reflect.apply(KsEventTarget.prototype.addEventListener, this.#eventTarget, args);
  }

  removeEventListener(...args: Parameters<KsEventTarget["removeEventListener"]>): void {
    Reflect.apply(KsEventTarget.prototype.removeEventListener, this.#eventTarget, args);
  }

  dispatchEvent(...args: Parameters<KsEventTarget["dispatchEvent"]>): boolean {
    return Reflect.apply(KsEventTarget.prototype.dispatchEvent, this.#eventTarget, args) as boolean;
  }

  get length(): number {
    return this._tracks().length;
  }

  getTrackById(id: string | null | undefined): TextTrack | null {
    if (id === null || id === undefined) return null;
    const key = String(id);
    return this._tracks().find((track) => track.id === key) ?? null;
  }

  _tracks(): TextTrack[] {
    const tracks: TextTrack[] = [];
    const children = this.#media.children;
    for (let i = 0; i < children.length; i++) {
      const child = children[i];
      if (child && child.localName === "track") tracks.push(makeTextTrack(child));
    }
    tracks.push(...this.#added);
    return tracks;
  }

  _addTrack(track: TextTrack): void {
    this.#added.push(track);
    this._dispatchAddTrack(track);
  }

  // A <track> child already belongs to _tracks() through the DOM, so only its event fires.
  _dispatchAddTrack(track: TextTrack): void {
    this.dispatchEvent(new TrackEvent("addtrack", { track }));
  }

  [Symbol.iterator](): IterableIterator<TextTrack> {
    return this._tracks()[Symbol.iterator]();
  }
}

defineEventHandler(TextTrackCue.prototype, "onenter", "enter");
defineEventHandler(TextTrackCue.prototype, "onexit", "exit");
defineEventHandler(TextTrack.prototype, "oncuechange", "cuechange");
defineEventHandler(TextTrackList.prototype, "onchange", "change");
defineEventHandler(TextTrackList.prototype, "onaddtrack", "addtrack");
defineEventHandler(TextTrackList.prototype, "onremovetrack", "removetrack");

finalizeInterface(TextTrackCue, idlInterfaceMeta("TextTrackCue", { parent: KsEventTarget }));
finalizeInterface(TextTrack, idlInterfaceMeta("TextTrack", { parent: KsEventTarget }));
finalizeInterface(TextTrackCueList, idlInterfaceMeta("TextTrackCueList"));
finalizeInterface(TextTrackList, idlInterfaceMeta("TextTrackList", { parent: KsEventTarget }));
finalizeInterface(TrackEvent, idlInterfaceMeta("TrackEvent", { parent: KsEvent }));
// The pinned IDL has no VTTCue interface object, so its name is not set by finalizeInterface.
Object.defineProperty(VTTCue.prototype, Symbol.toStringTag, {
  value: "VTTCue",
  writable: false,
  enumerable: false,
  configurable: true,
});

ksGlobalByKey.TextTrackCue = TextTrackCue;
ksGlobalByKey.VTTCue = VTTCue;
ksGlobalByKey.TextTrackCueList = TextTrackCueList;
ksGlobalByKey.TextTrack = TextTrack;
ksGlobalByKey.TextTrackList = TextTrackList;
ksGlobalByKey.TrackEvent = TrackEvent;

// One TextTrack per <track> element, so HTMLTrackElement.track is [SameObject]
// and the media element's textTracks list reuses the same objects.
const textTrackCache = new WeakMap<Element, TextTrack>();

function trackAttribute(trackEl: Element, name: string): string {
  return trackEl.getAttribute(name) ?? "";
}

function trackKind(trackEl: Element): Idl.TextTrackKind {
  const raw = trackEl.getAttribute("kind");
  if (raw === null) return "subtitles";
  const lower = asciiLowercaseFast(raw);
  return isTextTrackKind(lower) ? lower : "metadata";
}

function mediaAncestor(trackEl: Element): Element | null {
  let current: Element | null = trackEl.parentElement;
  while (current !== null) {
    const name = current.localName;
    if (name === "video" || name === "audio") return current;
    current = current.parentElement;
  }
  return null;
}

// A <track> resource belongs to a media element only when it is that element's child.
function mediaParent(trackEl: Element): Element | null {
  const parent = trackEl.parentElement;
  if (parent === null) return null;
  const name = parent.localName;
  return name === "video" || name === "audio" ? parent : null;
}

const TRACK_READY_NONE = 0;
const TRACK_READY_LOADING = 1;
const TRACK_READY_LOADED = 2;
const TRACK_READY_ERROR = 3;

interface TrackLoadState {
  generation: number;
  readyState: number;
  source: string | null;
  inFlight: boolean;
}

const trackLoadStates = new WeakMap<Element, TrackLoadState>();

function trackLoadState(trackEl: Element): TrackLoadState {
  let state = trackLoadStates.get(trackEl);
  if (state === undefined) {
    state = {
      generation: 0,
      readyState: TRACK_READY_NONE,
      source: null,
      inFlight: false,
    };
    trackLoadStates.set(trackEl, state);
  }
  return state;
}

function dispatchTrackEvent(trackEl: Element, type: "load" | "error"): void {
  try {
    trackEl.dispatchEvent(new KsEvent(type, { bubbles: false, cancelable: false }));
  } catch {}
}

function finishTextTrackLoad(trackEl: Element, generation: number, text: string | null): void {
  const state = trackLoadState(trackEl);
  if (state.generation !== generation) return;
  if (!trackEl.isConnected) {
    state.inFlight = false;
    return;
  }
  const parsed = text === null ? null : parseWebVtt(text);
  if (parsed === null) {
    state.inFlight = false;
    state.readyState = TRACK_READY_ERROR;
    dispatchTrackEvent(trackEl, "error");
    return;
  }
  const track = makeTextTrack(trackEl);
  try {
    track._replaceCues(
      parsed.map((cue) => {
        const vttCue = new VTTCue(cue.startTime, cue.endTime, cue.text);
        vttCue.id = cue.id;
        return vttCue;
      }),
    );
  } catch {
    // A malformed cue must surface as a track error, not a rejected promise that leaves
    // inFlight set forever.
    state.readyState = TRACK_READY_ERROR;
    state.inFlight = false;
    dispatchTrackEvent(trackEl, "error");
    return;
  }
  state.readyState = TRACK_READY_LOADED;
  state.inFlight = false;
  dispatchTrackEvent(trackEl, "load");
}

function beginTextTrackLoad(trackEl: Element, state: TrackLoadState, src: string): void {
  const generation = state.generation;
  state.readyState = TRACK_READY_LOADING;
  state.inFlight = true;
  let url: string | null = null;
  try {
    url = new URL(src, trackEl.baseURI || pageUrl).href;
  } catch {}
  // PageScript fetches the text through the same trusted path as other subresources.
  const fetchText = getInternalState().fetchTextTrack;
  if (url === null || typeof fetchText !== "function") {
    queueMicrotask(() => finishTextTrackLoad(trackEl, generation, null));
    return;
  }
  let pending: Promise<string | null>;
  try {
    pending = fetchText(url);
  } catch {
    queueMicrotask(() => finishTextTrackLoad(trackEl, generation, null));
    return;
  }
  pending.then(
    (text) => finishTextTrackLoad(trackEl, generation, text),
    () => finishTextTrackLoad(trackEl, generation, null),
  );
}

function reloadTextTrack(trackEl: Element): void {
  const src = trackEl.getAttribute("src");
  const state = trackLoadState(trackEl);
  state.generation++;
  state.inFlight = false;
  state.source = src;
  // The previous resource's cues no longer describe this source.
  textTrackCache.get(trackEl)?._replaceCues([]);
  if (src === null || src === "" || !trackEl.isConnected) {
    state.readyState = TRACK_READY_NONE;
    return;
  }
  beginTextTrackLoad(trackEl, state, src);
}

function isInsideTemplate(el: Element): boolean {
  let cur = el.parentElement;
  while (cur !== null) {
    if (cur.localName === "template") return true;
    cur = cur.parentElement;
  }
  return false;
}

function startTextTrackLoadIfNeeded(trackEl: Element): void {
  if (!trackEl.isConnected || isInsideTemplate(trackEl)) return;
  const src = trackEl.getAttribute("src");
  if (src === null || src === "") return;
  // A track outside a media element is inert, and a disabled track has no resource.
  if (mediaParent(trackEl) === null) return;
  if (makeTextTrack(trackEl).mode === "disabled") return;
  const state = trackLoadState(trackEl);
  if (state.inFlight) return;
  if (state.readyState === TRACK_READY_LOADED && state.source === src) return;
  state.generation++;
  state.source = src;
  beginTextTrackLoad(trackEl, state, src);
}

// The TextTrack of an inserted <track> joins its media element's list, which is when the
// media element fires addtrack.
// https://html.spec.whatwg.org/#dom-media-texttracks
const announcedTrackMedia = new WeakMap<Element, Element>();
const dynamicallyInsertedTracks = new WeakSet<Element>();
const scheduledDefaultSelection = new WeakSet<Element>();

function applyDefaultTrackSelection(media: Element): void {
  if (defaultModeMedia.has(media)) return;
  const children = media.children;
  for (let i = 0; i < children.length; i++) {
    const child = children[i];
    if (child && child.localName === "track" && child.hasAttribute("default")) {
      makeTextTrack(child)._applyDefaultMode();
      return;
    }
  }
}

function scheduleDefaultTrackSelection(media: Element): void {
  if (defaultModeMedia.has(media) || scheduledDefaultSelection.has(media)) return;
  scheduledDefaultSelection.add(media);
  queueMicrotask(() => {
    scheduledDefaultSelection.delete(media);
    applyDefaultTrackSelection(media);
  });
}

function announceTrackInsertion(trackEl: Element): void {
  const media = mediaParent(trackEl);
  if (media === null) return;
  if (announcedTrackMedia.get(trackEl) === media) return;
  announcedTrackMedia.set(trackEl, media);
  mediaTextTrackList(media)._dispatchAddTrack(makeTextTrack(trackEl));
}

// A <track> starts loading when it gains a source and joins the document. The insertion
// hook covers a source written before appendChild; makeTextTrack covers parsed markup.
getInternalState().afterTrackInsert = (trackEl: unknown) => {
  if (trackEl instanceof Element && trackEl.localName === "track") {
    dynamicallyInsertedTracks.add(trackEl);
    announceTrackInsertion(trackEl);
    const media = mediaParent(trackEl);
    if (media !== null && trackEl.hasAttribute("default")) {
      scheduleDefaultTrackSelection(media);
    }
    startTextTrackLoadIfNeeded(trackEl);
  }
};

function makeTextTrack(trackEl: Element): TextTrack {
  const cached = textTrackCache.get(trackEl);
  if (cached) return cached;
  const track = new TextTrack(INTERNAL_CONSTRUCT, {
    kind: () => trackKind(trackEl),
    label: () => trackAttribute(trackEl, "label"),
    language: () => trackAttribute(trackEl, "srclang"),
    id: () => trackAttribute(trackEl, "id"),
    mode: "disabled",
    media: () => mediaAncestor(trackEl),
    trackElement: trackEl,
  });
  textTrackCache.set(trackEl, track);
  if (!dynamicallyInsertedTracks.has(trackEl)) {
    const media = mediaParent(trackEl);
    if (media !== null) applyDefaultTrackSelection(media);
  }
  startTextTrackLoadIfNeeded(trackEl);
  return track;
}

const trackInheritedChangeSteps = HTMLTrackElement.prototype[attributeChangeSteps];
HTMLTrackElement.prototype[attributeChangeSteps] = function (
  this: InstanceType<typeof HTMLTrackElement>,
  localName: string,
  value: string | null,
): void {
  trackInheritedChangeSteps.call(this, localName, value);
  if (localName === "src") {
    reloadTextTrack(this);
  } else if (localName === "default" && value !== null) {
    const media = mediaParent(this);
    if (media !== null) scheduleDefaultTrackSelection(media);
  }
};

defineAttribute(HTMLTrackElement.prototype, "track", {
  get() {
    return makeTextTrack(this);
  },
});
// finalizeInterface installs these from the pinned IDL as well; defining them
// here keeps the constants available before buildDocument finalizes the class.
const TRACK_READY_STATE_CONSTANTS: ReadonlyArray<readonly [string, number]> = [
  ["NONE", TRACK_READY_NONE],
  ["LOADING", TRACK_READY_LOADING],
  ["LOADED", TRACK_READY_LOADED],
  ["ERROR", TRACK_READY_ERROR],
];
for (const [name, value] of TRACK_READY_STATE_CONSTANTS) {
  const descriptor: PropertyDescriptor = {
    value,
    writable: false,
    enumerable: true,
    configurable: true,
  };
  Object.defineProperty(HTMLTrackElement, name, descriptor);
  Object.defineProperty(HTMLTrackElement.prototype, name, descriptor);
}
Object.defineProperty(HTMLTrackElement.prototype, "readyState", {
  configurable: true,
  enumerable: true,
  get(this: Element) {
    return trackLoadState(this).readyState;
  },
});

const mediaPaused = new WeakMap<object, boolean>();

// Resource selection is asynchronous, so setting src or calling load() only
// queues the first event; several calls in one turn share it.
const pendingLoadstart = new WeakSet<object>();

function queueMediaLoadstart(media: object): void {
  if (pendingLoadstart.has(media)) return;
  pendingLoadstart.add(media);
  queueMicrotask(() => {
    pendingLoadstart.delete(media);
    try {
      (media as Element).dispatchEvent(
        new KsEvent("loadstart", { bubbles: false, cancelable: false }),
      );
    } catch {}
  });
}

// Ranges with nothing in them: start() and end() throw for any index.
function emptyTimeRanges(): Idl.TimeRanges {
  const outOfRange = (): never => {
    throw new DOMException("Index out of range", "IndexSizeError");
  };
  return { length: 0, start: outOfRange, end: outOfRange };
}

// The reflections below the class install these, and tag-attributes.ts
// installs crossOrigin. mediaGroup is not in the IDL any more.
interface HTMLMediaElement extends Pick<
  Idl.HTMLMediaElement,
  "preload" | "loading" | "autoplay" | "loop" | "controls" | "defaultMuted" | "crossOrigin"
> {
  mediaGroup: string;
}

// One TextTrackList per media element, so textTracks is [SameObject] and stays
// live as <track> children and addTextTrack() tracks change.
const textTrackLists = new WeakMap<object, TextTrackList>();

function mediaTextTrackList(mediaEl: Element): TextTrackList {
  const cached = textTrackLists.get(mediaEl);
  if (cached) return cached;
  const list = new TextTrackList(INTERNAL_CONSTRUCT, mediaEl);
  const proxied = indexedProxy(list, () => list._tracks());
  list._bindEventTarget(proxied);
  textTrackLists.set(mediaEl, proxied);
  return proxied;
}

// The media element interfaces with nothing to play: playback state reads as
// an empty, paused element, play() and pause() only fire their events, and
// the setters accept and drop what they get.
class HTMLMediaElement extends HTMLElement implements Idl.HTMLMediaElement {
  constructor(nodeId: number, info: WrapperInfo, token?: symbol) {
    super(nodeId, info);
    checkInternalConstruct(token, "HTMLMediaElement");
  }
  get textTracks(): TextTrackList {
    return mediaTextTrackList(this);
  }
  canPlayType(_type: string): Idl.CanPlayTypeResult {
    return "";
  }
  fastSeek(_time: number): void {
    /* no-op */
  }
  load(): void {
    mediaPlaybackStarted.delete(this);
    queueMediaLoadstart(this);
  }
  [attributeChangeSteps](localName: string, value: string | null): void {
    super[attributeChangeSteps](localName, value);
    if (localName === "src") {
      mediaPlaybackStarted.delete(this);
      if (value !== null) queueMediaLoadstart(this);
    }
  }
  // Playback is unsupported, but play() and pause() still update state and fire events.
  // https://html.spec.whatwg.org/#dom-media-play
  play(): Promise<void> {
    if (mediaPaused.get(this) !== false) {
      mediaPaused.set(this, false);
      mediaPlaybackStarted.add(this);
      queueMicrotask(() => {
        try {
          this.dispatchEvent(new KsEvent("play", { bubbles: false, cancelable: false }));
        } catch {}
      });
    }
    return Promise.resolve();
  }
  pause(): void {
    if (mediaPaused.get(this) === false) {
      mediaPaused.set(this, true);
      queueMicrotask(() => {
        try {
          this.dispatchEvent(new KsEvent("pause", { bubbles: false, cancelable: false }));
        } catch {}
      });
    }
  }
  addTextTrack(kind: string, label?: string | null, language?: string | null): TextTrack {
    if (typeof kind !== "string" || !isTextTrackKind(kind)) {
      throw new TypeError("Failed to execute 'addTextTrack': invalid kind.");
    }
    const media = this;
    const track = new TextTrack(INTERNAL_CONSTRUCT, {
      kind: () => kind,
      label: () => optionalString(label, ""),
      language: () => optionalString(language, ""),
      id: () => "",
      mode: "hidden",
      media: () => media,
      trackElement: null,
    });
    mediaTextTrackList(this)._addTrack(track);
    return track;
  }
  get currentSrc(): string {
    return this.getAttribute("src") || "";
  }
  get readyState(): number {
    return 0; /* HAVE_NOTHING */
  }
  get networkState(): number {
    return 0; /* NETWORK_EMPTY */
  }
  get duration(): number {
    return NaN;
  }
  get paused(): boolean {
    return mediaPaused.get(this) !== false;
  }
  get ended(): boolean {
    return false;
  }
  get seeking(): boolean {
    return false;
  }
  get muted(): boolean {
    return false;
  }
  set muted(_v: boolean) {}
  get volume(): number {
    return 1;
  }
  set volume(_v: number) {}
  get playbackRate(): number {
    return 1;
  }
  set playbackRate(_v: number) {}
  get defaultPlaybackRate(): number {
    return 1;
  }
  set defaultPlaybackRate(_v: number) {}
  get currentTime(): number {
    return 0;
  }
  set currentTime(_v: number) {}
  get buffered(): Idl.TimeRanges {
    return emptyTimeRanges();
  }
  get seekable(): Idl.TimeRanges {
    return emptyTimeRanges();
  }
  get played(): Idl.TimeRanges {
    return emptyTimeRanges();
  }
  get audioTracks(): ReturnType<typeof emptyTrackList> {
    return emptyTrackList();
  }
  get videoTracks(): ReturnType<typeof emptyTrackList> {
    return emptyTrackList();
  }
  get error(): Idl.MediaError | null {
    return null;
  }
}

function emptyTrackList() {
  return Object.assign([], {
    length: 0,
    getTrackById() {
      return null;
    },
    addEventListener() {},
    removeEventListener() {},
  });
}

// Audio and video extend HTMLElement here, not HTMLMediaElement as the IDL
// says, so each gets its own copy of the media members.
type MediaMembers = Omit<HTMLMediaElement, keyof HTMLElement>;
function copyMediaMembers(target: typeof HTMLElement): void {
  for (const key of Reflect.ownKeys(HTMLMediaElement.prototype)) {
    if (key === "constructor") continue;
    const desc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, key);
    if (desc) Object.defineProperty(target.prototype, key, desc);
  }
}

const MEDIA_CONSTANTS: ReadonlyArray<readonly [string, number]> = [
  ["NETWORK_EMPTY", 0],
  ["NETWORK_IDLE", 1],
  ["NETWORK_LOADING", 2],
  ["NETWORK_NO_SOURCE", 3],
  ["HAVE_NOTHING", 0],
  ["HAVE_METADATA", 1],
  ["HAVE_CURRENT_DATA", 2],
  ["HAVE_FUTURE_DATA", 3],
  ["HAVE_ENOUGH_DATA", 4],
];

// WebIDL constants live on both the interface object and its prototype object.
// https://webidl.spec.whatwg.org/#idl-constants
function installMediaConstants(ctor: { readonly prototype: object }): void {
  for (const [name, value] of MEDIA_CONSTANTS) {
    const descriptor: PropertyDescriptor = {
      value,
      writable: false,
      enumerable: true,
      configurable: false,
    };
    Object.defineProperty(ctor, name, descriptor);
    Object.defineProperty(ctor.prototype, name, descriptor);
  }
}

interface HTMLAudioElement extends MediaMembers {}
class HTMLAudioElement extends HTMLElement implements Idl.HTMLAudioElement {
  constructor(nodeId: number, info: WrapperInfo, token?: symbol) {
    super(nodeId, info);
    checkInternalConstruct(token, "HTMLAudioElement");
  }
}

// The reflections below install these.
interface HTMLVideoElement
  extends MediaMembers, Pick<Idl.HTMLVideoElement, "width" | "height" | "poster" | "playsInline"> {}
class HTMLVideoElement extends HTMLElement implements Idl.HTMLVideoElement {
  constructor(nodeId: number, info: WrapperInfo, token?: symbol) {
    super(nodeId, info);
    checkInternalConstruct(token, "HTMLVideoElement");
  }
}

// Media loading follows the eager/lazy reflection used by images and iframes.
// HTML leaves missing and invalid preload defaults to the UA; this uses metadata and auto.
// https://html.spec.whatwg.org/#attr-media-preload
defineReflectedEnumWithDefaults(
  HTMLMediaElement.prototype,
  "preload",
  "preload",
  ["none", "metadata", "auto"],
  "metadata",
  "auto",
);
defineReflectedEnumWithDefaults(
  HTMLMediaElement.prototype,
  "loading",
  "loading",
  ["eager", "lazy"],
  "eager",
  "eager",
);
defineReflectedString(HTMLMediaElement.prototype, "mediaGroup", "mediagroup");
defineReflectedBoolean(HTMLMediaElement.prototype, "autoplay", "autoplay");
defineReflectedBoolean(HTMLMediaElement.prototype, "loop", "loop");
defineReflectedBoolean(HTMLMediaElement.prototype, "controls", "controls");
defineReflectedBoolean(HTMLMediaElement.prototype, "defaultMuted", "muted");
copyMediaMembers(HTMLAudioElement);
copyMediaMembers(HTMLVideoElement);
installMediaConstants(HTMLMediaElement);
installMediaConstants(HTMLAudioElement);
installMediaConstants(HTMLVideoElement);
defineReflectedUnsignedLong(HTMLVideoElement.prototype, "width", "width", 0);
defineReflectedUnsignedLong(HTMLVideoElement.prototype, "height", "height", 0);
defineReflectedUrl(HTMLVideoElement.prototype, "poster", "poster");
defineReflectedBoolean(HTMLVideoElement.prototype, "playsInline", "playsinline");

defineReflectedString(HTMLSourceElement.prototype, "media", "media");
defineReflectedString(HTMLSourceElement.prototype, "sizes", "sizes");
defineReflectedString(HTMLSourceElement.prototype, "srcset", "srcset");
defineReflectedString(HTMLSourceElement.prototype, "type", "type");
// width and height are unsigned long reflections, unlike iframe and embed.
// https://html.spec.whatwg.org/#dom-source-width
defineReflectedUnsignedLong(HTMLSourceElement.prototype, "width", "width", 0);
defineReflectedUnsignedLong(HTMLSourceElement.prototype, "height", "height", 0);
defineReflectedEnumWithDefaults(
  HTMLTrackElement.prototype,
  "kind",
  "kind",
  ["subtitles", "captions", "descriptions", "chapters", "metadata"],
  "subtitles",
  "metadata",
);
defineReflectedString(HTMLTrackElement.prototype, "srclang", "srclang");
defineReflectedString(HTMLTrackElement.prototype, "label", "label");
defineReflectedBoolean(HTMLTrackElement.prototype, "default", "default");

export { HTMLAudioElement, HTMLMediaElement, HTMLVideoElement };
