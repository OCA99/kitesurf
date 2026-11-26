// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Implements CDP Fetch interception commands for pausing and resuming requests.

import type { DispatchCtx } from "./dispatch.ts";
import { defineDomain, stub } from "./domain.ts";
import {
  endSessionInterception,
  ensureInterception,
  getInterception,
  INTERCEPT_SCOPE_CONNECTION,
  INTERCEPT_SCOPE_FRAME,
  INTERCEPT_SCOPE_NONE,
  INTERCEPT_SCOPE_TARGET,
  MAX_GLOB_PATTERN_CHARS,
  MAX_GLOB_PATTERNS,
  resolveParked,
  takeOverInterception,
  type AttachOrder,
  type InterceptAction,
  type InterceptScope,
} from "./fetch-interception.ts";
import { findSessionOwner } from "./target.ts";

export const fetchDomain = defineDomain("Fetch", {
  methods: {
    "Fetch.enable": (ctx, req) => {
      const raw = req.params?.patterns ?? [{ urlPattern: "*" }];
      const active = raw.filter((p) => (p.requestStage ?? "Request") === "Request");
      if (active.length > MAX_GLOB_PATTERNS) {
        throw new Error(
          `Invalid patterns: ${active.length} exceeds the ${MAX_GLOB_PATTERNS} pattern limit`,
        );
      }
      for (const p of active) {
        const pattern = p.urlPattern ?? "*";
        if (pattern.length > MAX_GLOB_PATTERN_CHARS) {
          throw new Error(
            `Invalid urlPattern: ${pattern.length} characters exceeds the ` +
              `${MAX_GLOB_PATTERN_CHARS} character limit`,
          );
        }
      }
      const sessionId = req.sessionId;
      const { scope, attachOrder } = sessionPlacement(ctx, sessionId);
      const st = ensureInterception(ctx.connectionId, sessionId, scope, attachOrder);
      takeOverInterception(st, ctx.client.id);
      st.patterns = active.map((p) => ({
        pattern: p.urlPattern ?? "*",
        resourceType: p.resourceType,
      }));
      // Only the owner hears its pauses, also for a Fetch.enable on the root session.
      st.emit = (params) => ctx.emitToClient({ method: "Fetch.requestPaused", params, sessionId });
      return {};
    },

    // Another client's Fetch.disable leaves the owner's interception running.
    "Fetch.disable": (ctx, req) => {
      const st = getInterception(ctx.connectionId, req.sessionId);
      if (st?.ownerClientId === ctx.client.id) {
        endSessionInterception(ctx.connectionId, req.sessionId);
      }
      return {};
    },

    "Fetch.continueRequest": (ctx, req) => {
      const p = req.params!;
      const action: InterceptAction = {
        kind: "continue",
        url: p.url,
        method: p.method,
        headers: p.headers,
        postData: p.postData,
      };
      resolveOrThrow(ctx, req.sessionId, p.requestId, action);
      return {};
    },

    "Fetch.fulfillRequest": (ctx, req) => {
      const p = req.params!;
      // Chrome rejects a phrase that is not a valid HTTP reason-phrase; Response would throw later.
      if (p.responsePhrase !== undefined && !/^[\t\x20-\x7e\x80-\xff]*$/.test(p.responsePhrase)) {
        throw new Error("Invalid http status code or phrase");
      }
      resolveOrThrow(ctx, req.sessionId, p.requestId, {
        kind: "fulfill",
        responseCode: p.responseCode,
        responsePhrase: p.responsePhrase,
        responseHeaders: p.responseHeaders,
        body: p.body,
      });
      return {};
    },

    "Fetch.failRequest": (ctx, req) => {
      const p = req.params!;
      resolveOrThrow(ctx, req.sessionId, p.requestId, {
        kind: "fail",
        errorReason: p.errorReason,
      });
      return {};
    },

    "Fetch.continueWithAuth": stub,
  },
});

// The requests a session's Fetch.enable can pause: the root and browser-target sessions cover
// the connection, a page session its target's frames, a frame session its frame. An unknown
// session fails, as in Chrome, so it leaves no state that nothing would remove.
function sessionPlacement(
  ctx: DispatchCtx,
  sessionId: string | undefined,
): { scope: InterceptScope; attachOrder: AttachOrder } {
  if (!sessionId) return { scope: () => INTERCEPT_SCOPE_CONNECTION, attachOrder: () => -1 };
  const owner = findSessionOwner(ctx, sessionId);
  if (!owner) throw new Error("Session with given id not found.");
  const { target, frame } = owner;
  const sessions = frame?.sessions ?? target.sessions;
  const attachOrder = () => indexOfSession(sessions, sessionId);
  if (target.type === "browser") return { scope: () => INTERCEPT_SCOPE_CONNECTION, attachOrder };
  if (frame) {
    const frameId = frame.frameId;
    const scope = (id: string) => (id === frameId ? INTERCEPT_SCOPE_FRAME : INTERCEPT_SCOPE_NONE);
    return { scope, attachOrder };
  }
  const scope = (id: string) =>
    id === target.frameId || target.frames.has(id) ? INTERCEPT_SCOPE_TARGET : INTERCEPT_SCOPE_NONE;
  return { scope, attachOrder };
}

// A session Set keeps attach order.
function indexOfSession(sessions: ReadonlySet<string>, sessionId: string): number {
  let i = 0;
  for (const s of sessions) {
    if (s === sessionId) return i;
    i++;
  }
  return -1;
}

// Only the session that paused a request, and only the client that owns its interception, can
// answer it; any other id is unknown to them.
function resolveOrThrow(
  ctx: DispatchCtx,
  sessionId: string | undefined,
  interceptionId: string,
  action: InterceptAction,
): void {
  const st = getInterception(ctx.connectionId, sessionId);
  if (!st || st.ownerClientId !== ctx.client.id || !resolveParked(st, interceptionId, action)) {
    throw new Error("Invalid InterceptionId.");
  }
}
