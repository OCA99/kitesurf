// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import type Protocol from "devtools-protocol";

export type HeaderEntry = Protocol.Fetch.HeaderEntry;

export type InterceptAction =
  | {
      kind: "continue";
      url?: string;
      method?: string;
      headers?: HeaderEntry[];
      postData?: string;
    }
  | {
      kind: "fulfill";
      responseCode: number;
      responsePhrase?: string;
      responseHeaders?: HeaderEntry[];
      body?: string;
    }
  | { kind: "fail"; errorReason: string };

interface CompiledPattern {
  pattern: string;
  resourceType?: string;
}

export interface ParkedRequest {
  interceptionId: string;
  frameId: string;
  verdict?: InterceptAction;
}

/**
 * How closely a session covers a request's frame. A request pauses only in the closest session
 * whose patterns match it, so a sibling target's session never sees or answers it.
 */
export const INTERCEPT_SCOPE_NONE = 0;
export const INTERCEPT_SCOPE_CONNECTION = 1;
export const INTERCEPT_SCOPE_TARGET = 2;
export const INTERCEPT_SCOPE_FRAME = 3;

export type InterceptScope = (frameId: string) => number;

/**
 * Where a session stands among its owner's sessions, read when a request arrives. Between two
 * sessions with the same scope, the later attached one pauses the request, as in Chrome.
 */
export type AttachOrder = () => number;

const coversEveryFrame: InterceptScope = () => INTERCEPT_SCOPE_CONNECTION;
const attachedFirst: AttachOrder = () => -1;

// One budget for the connection's paused requests, in park order, so more sessions do not
// raise the cap.
interface SharedParking {
  nextId: number;
  parked: Map<string, { st: FetchInterceptionState; entry: ParkedRequest }>;
}

/** One CDP session's Fetch interception, as Chrome keeps it per session. */
export interface FetchInterceptionState {
  patterns: CompiledPattern[];
  emit: (params: Protocol.Fetch.RequestPausedEvent) => void;
  // The client whose Fetch.enable installed `emit`. Only it resolves the pauses and disables.
  ownerClientId: string | null;
  parked: Map<string, ParkedRequest>;
  pendingEmits: Protocol.Fetch.RequestPausedEvent[];
  scope: InterceptScope;
  attachOrder: AttachOrder;
  // Shared by the connection's sessions, so an interception id names one request.
  shared: SharedParking;
}

interface ConnectionInterception {
  sessions: Map<string, FetchInterceptionState>;
  shared: SharedParking;
}

const registry = new Map<string, ConnectionInterception>();

/** Most requests one connection keeps paused, across all of its sessions. */
export const MAX_PARKED = 500;

const MAX_PENDING_EMITS = 200;

const PARK_TIMEOUT_MS = 5_000;
const VERDICT_POLL_INTERVAL_MS = 20;

// The root session of a connection has no id.
function sessionKey(sessionId: string | undefined): string {
  return sessionId ?? "";
}

export function ensureInterception(
  connectionId: string,
  sessionId?: string,
  scope: InterceptScope = coversEveryFrame,
  attachOrder: AttachOrder = attachedFirst,
): FetchInterceptionState {
  let conn = registry.get(connectionId);
  if (!conn) {
    conn = { sessions: new Map(), shared: { nextId: 1, parked: new Map() } };
    registry.set(connectionId, conn);
  }
  const key = sessionKey(sessionId);
  let st = conn.sessions.get(key);
  if (!st) {
    st = {
      patterns: [],
      emit: () => {},
      ownerClientId: null,
      parked: new Map(),
      pendingEmits: [],
      scope,
      attachOrder,
      shared: conn.shared,
    };
    conn.sessions.set(key, st);
  }
  st.scope = scope;
  st.attachOrder = attachOrder;
  return st;
}

/** The interception a session's Fetch.enable started, until Fetch.disable or detach ends it. */
export function getInterception(
  connectionId: string,
  sessionId?: string,
): FetchInterceptionState | undefined {
  return registry.get(connectionId)?.sessions.get(sessionKey(sessionId));
}

/**
 * The interception that pauses a request of `frameId`: the closest session that matches it, and
 * of those the last attached.
 */
export function selectInterception(
  connectionId: string,
  frameId: string,
  url: string,
  resourceType: string,
): FetchInterceptionState | undefined {
  const conn = registry.get(connectionId);
  if (!conn) return undefined;
  let best: FetchInterceptionState | undefined;
  let bestScope = INTERCEPT_SCOPE_NONE;
  let bestOrder = -Infinity;
  for (const st of conn.sessions.values()) {
    if (st.patterns.length === 0) continue;
    const scope = st.scope(frameId);
    if (scope < bestScope || scope === INTERCEPT_SCOPE_NONE) continue;
    const order = st.attachOrder();
    if (scope === bestScope && order <= bestOrder) continue;
    if (!interceptionMatches(st, url, resourceType)) continue;
    best = st;
    bestScope = scope;
    bestOrder = order;
  }
  return best;
}

/**
 * Whether any session on the connection could pause this URL. Prefetch and cache paths that know
 * no frame use it to stay off the network, so it errs toward true.
 */
export function anyInterceptionMatches(
  connectionId: string,
  url: string,
  resourceType: string,
): boolean {
  const conn = registry.get(connectionId);
  if (!conn) return false;
  for (const st of conn.sessions.values()) {
    if (interceptionMatches(st, url, resourceType)) return true;
  }
  return false;
}

export function releaseAllParked(st: FetchInterceptionState): void {
  for (const p of st.parked.values()) {
    p.verdict ??= { kind: "continue" };
  }
}

/** Continues every request a closed target left paused, in whichever session paused it. */
export function releaseParkedForFrames(connectionId: string, frameIds: ReadonlySet<string>): void {
  const conn = registry.get(connectionId);
  if (!conn) return;
  for (const st of conn.sessions.values()) {
    for (const p of st.parked.values()) {
      if (frameIds.has(p.frameId)) p.verdict ??= { kind: "continue" };
    }
  }
}

// Like Chrome, interception ends with Fetch.disable or with the session that enabled it;
// otherwise every later request parks for a verdict nobody can send.
export function endSessionInterception(connectionId: string, sessionId: string | undefined): void {
  const conn = registry.get(connectionId);
  const key = sessionKey(sessionId);
  const st = conn?.sessions.get(key);
  if (!conn || !st) return;
  endInterception(conn, key, st);
}

function endInterception(conn: ConnectionInterception, key: string, st: FetchInterceptionState) {
  releaseAllParked(st);
  st.patterns = [];
  st.pendingEmits = [];
  st.emit = () => {};
  st.ownerClientId = null;
  conn.sessions.delete(key);
}

/**
 * Makes `clientId` the owner. Another client's paused requests continue unchanged, and the
 * pauses it was not yet told of are dropped, so no client answers a pause it never saw.
 */
export function takeOverInterception(st: FetchInterceptionState, clientId: string): void {
  if (st.ownerClientId !== null && st.ownerClientId !== clientId) {
    releaseAllParked(st);
    st.pendingEmits = [];
  }
  st.ownerClientId = clientId;
}

/** Stops every interception `clientId` owns, as Fetch.disable does. */
export function disableInterceptionForClient(connectionId: string, clientId: string): void {
  const conn = registry.get(connectionId);
  if (!conn) return;
  for (const [key, st] of Array.from(conn.sessions)) {
    if (st.ownerClientId === clientId) endInterception(conn, key, st);
  }
}

export function unregisterInterception(connectionId: string): void {
  const conn = registry.get(connectionId);
  if (conn) for (const st of conn.sessions.values()) releaseAllParked(st);
  registry.delete(connectionId);
}

/** Longest urlPattern accepted by Fetch.enable. */
export const MAX_GLOB_PATTERN_CHARS = 1024;

/**
 * Most request-stage patterns Fetch.enable retains for one session. Chrome has no cap and
 * clients register one pattern per route, so this stays well above real use.
 */
export const MAX_GLOB_PATTERNS = 1024;

// The four code units a JavaScript `.` refuses to match without the `s` flag.
function isLineTerminator(code: number): boolean {
  return code === 0x0a || code === 0x0d || code === 0x2028 || code === 0x2029;
}

// Matches a Fetch urlPattern without a RegExp, so no pattern can backtrack. `*` matches any
// run of code units and `?` one, both excluding line terminators like `.`; everything else is
// literal. Code units, not code points: the previous regex had no `u` flag.
export function globMatches(pattern: string, url: string): boolean {
  let i = 0;
  let j = 0;
  let star = -1;
  let mark = 0;
  while (i < url.length) {
    if (j < pattern.length) {
      const pc = pattern.charCodeAt(j);
      const uc = url.charCodeAt(i);
      if (pc === 0x2a) {
        star = j++;
        mark = i;
        continue;
      }
      if (pc === 0x3f ? !isLineTerminator(uc) : pc === uc) {
        i++;
        j++;
        continue;
      }
    }
    if (star >= 0 && mark < url.length && !isLineTerminator(url.charCodeAt(mark))) {
      // The last `*` takes one more code unit and matching resumes after it.
      mark++;
      i = mark;
      j = star + 1;
      continue;
    }
    return false;
  }
  while (j < pattern.length && pattern.charCodeAt(j) === 0x2a) j++;
  return j === pattern.length;
}

export function interceptionMatches(
  st: FetchInterceptionState,
  url: string,
  resourceType: string,
): boolean {
  if (url.startsWith("data:") || url.startsWith("blob:")) return false;
  return st.patterns.some((p) => {
    // The resourceType comparison is cheap; skip the glob for a pattern it excludes.
    if (p.resourceType && p.resourceType !== resourceType) return false;
    return globMatches(p.pattern, url);
  });
}

export function registerParked(
  st: FetchInterceptionState,
  info: {
    url: string;
    method: string;
    headers: Record<string, string>;
    postData?: string;
    resourceType: string;
    frameId: string;
    networkId: string;
  },
): ParkedRequest {
  const shared = st.shared;
  const interceptionId = `interception-job-${shared.nextId++}`;
  if (shared.parked.size >= MAX_PARKED) {
    const oldest = shared.parked.values().next().value;
    if (oldest) {
      // Awaiters keep this object, so resolve it before evicting the map entry.
      oldest.entry.verdict ??= { kind: "continue" };
      const evictedId = oldest.entry.interceptionId;
      forgetParked(oldest.st, evictedId);
      oldest.st.pendingEmits = oldest.st.pendingEmits.filter((e) => e.requestId !== evictedId);
    }
  }
  const entry: ParkedRequest = { interceptionId, frameId: info.frameId };
  st.parked.set(interceptionId, entry);
  shared.parked.set(interceptionId, { st, entry });
  st.pendingEmits.push({
    requestId: interceptionId,
    request: {
      url: info.url,
      method: info.method,
      headers: info.headers,
      postData: info.postData,
      initialPriority: info.resourceType === "Document" ? "VeryHigh" : "Medium",
      referrerPolicy: "strict-origin-when-cross-origin",
    },
    frameId: info.frameId,
    resourceType: info.resourceType as Protocol.Network.ResourceType,
    networkId: info.networkId,
  });
  if (st.pendingEmits.length > MAX_PENDING_EMITS) {
    st.pendingEmits.splice(0, st.pendingEmits.length - MAX_PENDING_EMITS);
  }
  return entry;
}

function forgetParked(st: FetchInterceptionState, interceptionId: string): void {
  st.parked.delete(interceptionId);
  st.shared.parked.delete(interceptionId);
}

export function drainInterception(connectionId: string): void {
  const conn = registry.get(connectionId);
  if (!conn) return;
  for (const st of conn.sessions.values()) {
    if (st.pendingEmits.length === 0) continue;
    const batch = st.pendingEmits;
    st.pendingEmits = [];
    for (const ev of batch) {
      try {
        st.emit(ev);
      } catch {
        return;
      }
    }
  }
}

export async function awaitVerdict(
  st: FetchInterceptionState,
  entry: ParkedRequest,
): Promise<InterceptAction> {
  const deadline = Date.now() + PARK_TIMEOUT_MS;
  for (;;) {
    const v = entry.verdict;
    if (v) {
      forgetParked(st, entry.interceptionId);
      return v;
    }
    if (Date.now() > deadline) {
      // A missing verdict continues so interception cannot hold egress indefinitely.
      forgetParked(st, entry.interceptionId);
      return { kind: "continue" };
    }
    await new Promise((r) => setTimeout(r, VERDICT_POLL_INTERVAL_MS));
  }
}

export function resolveParked(
  st: FetchInterceptionState,
  interceptionId: string,
  action: InterceptAction,
): boolean {
  const p = st.parked.get(interceptionId);
  if (!p || p.verdict) return false;
  p.verdict = action;
  return true;
}

export function errorReasonToNet(reason: string): string {
  switch (reason) {
    case "Aborted":
      return "net::ERR_ABORTED";
    case "AccessDenied":
      return "net::ERR_ACCESS_DENIED";
    case "AddressUnreachable":
      return "net::ERR_ADDRESS_UNREACHABLE";
    case "BlockedByClient":
      return "net::ERR_BLOCKED_BY_CLIENT";
    case "BlockedByResponse":
      return "net::ERR_BLOCKED_BY_RESPONSE";
    case "ConnectionAborted":
      return "net::ERR_CONNECTION_ABORTED";
    case "ConnectionClosed":
      return "net::ERR_CONNECTION_CLOSED";
    case "ConnectionFailed":
      return "net::ERR_CONNECTION_FAILED";
    case "ConnectionRefused":
      return "net::ERR_CONNECTION_REFUSED";
    case "ConnectionReset":
      return "net::ERR_CONNECTION_RESET";
    case "InternetDisconnected":
      return "net::ERR_INTERNET_DISCONNECTED";
    case "NameNotResolved":
      return "net::ERR_NAME_NOT_RESOLVED";
    case "TimedOut":
      return "net::ERR_TIMED_OUT";
    default:
      return "net::ERR_FAILED";
  }
}
