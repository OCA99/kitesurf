// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// handleWebSocket over a fake server socket: the order of the in-process hooks and the initial
// page, teardown, the two deadlines, a host hook that throws, and an extension's own commands.

import { createExecutionContext } from "cloudflare:test";
import { afterEach, describe, expect, it, vi } from "vitest";

import { handleWebSocket } from "../src/cdp/connection.ts";
import { getTracker } from "../src/cdp/network-events-registry.ts";
import type { DispatchCtx } from "../src/cdp/dispatch.ts";
import { parseCdpRequest, type CdpRequest, type CdpResponse } from "../src/cdp/types.ts";
import { isRecord } from "../src/guards.ts";
import type { EngineHost } from "../src/host.ts";
import { SESSION_ID_HEADER, type TelemetryEvent } from "../src/observability.ts";

interface FakeServer extends EventTarget {
  sent: string[];
  closes: Array<{ code: number; reason: string }>;
  accepted: number;
  accept(): void;
  send(data: string): void;
  close(code: number, reason: string): void;
}

// The server end of the pair. close() records the call and sends no close event, as a peer
// that has not answered the close frame yet.
function fakeServer(): FakeServer {
  const server = Object.assign(new EventTarget(), {
    sent: [] as string[],
    closes: [] as Array<{ code: number; reason: string }>,
    accepted: 0,
    accept() {
      server.accepted++;
    },
    send(data: string) {
      server.sent.push(data);
    },
    close(code: number, reason: string) {
      server.closes.push({ code, reason });
    },
  });
  const RealPair = WebSocketPair;
  vi.stubGlobal("WebSocketPair", function () {
    return { 0: Object.values(new RealPair())[0], 1: server };
  });
  return server;
}

function createdTargetIds(server: FakeServer): string[] {
  return server.sent
    .map(
      (s) => JSON.parse(s) as { method?: string; params?: { targetInfo?: { targetId: string } } },
    )
    .filter((m) => m.method === "Target.targetCreated")
    .map((m) => m.params?.targetInfo?.targetId ?? "");
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("handleWebSocket", () => {
  it("runs the in-process hooks before it creates the initial page", async () => {
    const server = fakeServer();
    let targetsSeenByOnCtx = -1;
    await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
      (dctx: DispatchCtx) => {
        targetsSeenByOnCtx = dctx.browser.targets.size;
      },
      {
        onDispatch: (dispatch) => {
          void dispatch({ id: 1, method: "Target.createTarget", params: { url: "about:blank" } });
        },
      },
    );
    await settle();
    expect(targetsSeenByOnCtx).toBe(0);
    // The hook's page and the initial page, each announced once.
    const ids = createdTargetIds(server);
    expect(ids).toHaveLength(2);
    expect(new Set(ids).size).toBe(2);
  });

  it("tears down once and sends one session_end when an error follows the close", async () => {
    const server = fakeServer();
    const events: TelemetryEvent[] = [];
    const host: EngineHost = { telemetry: () => ({ emit: (e) => events.push(e) }) };
    const r = await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
      undefined,
      { host },
    );
    const id = r.headers.get(SESSION_ID_HEADER) ?? "";
    expect(getTracker(id)).toBeDefined();
    server.dispatchEvent(Object.assign(new Event("close"), { code: 1000, wasClean: true }));
    server.dispatchEvent(new Event("error"));
    expect(getTracker(id)).toBeUndefined();
    const ends = events.filter((e) => e.name === "session_end");
    expect(ends).toHaveLength(1);
    expect(ends[0]?.fields).toMatchObject({ endReason: "close", closeCode: 1000, wasClean: 1 });
  });

  it("closes an idle socket once, also when the wall-clock cap passes during the close", async () => {
    vi.useFakeTimers();
    const server = fakeServer();
    await handleWebSocket(
      new Request("https://x/devtools/browser?ksIdleMs=1000&ksMaxSessionMs=5000"),
      {} as Env,
      createExecutionContext(),
    );
    await vi.advanceTimersByTimeAsync(1_500);
    expect(server.closes).toHaveLength(1);
    expect(server.closes[0]?.reason).toMatch(/idle for 1000 ms/);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(server.closes).toHaveLength(1);
  });

  it("fails before it accepts a socket when the connectionOptions hook throws", async () => {
    const server = fakeServer();
    const host: EngineHost = {
      connectionOptions: () => {
        throw new Error("host hook failed");
      },
    };
    await expect(
      handleWebSocket(
        new Request("https://x/devtools/browser"),
        {} as Env,
        createExecutionContext(),
        undefined,
        { host },
      ),
    ).rejects.toThrow("host hook failed");
    expect(server.accepted).toBe(0);
  });
});

type Sent = {
  id?: number;
  sessionId?: string;
  method?: string;
  params?: Record<string, unknown>;
  result?: unknown;
};

function sent(server: FakeServer): Sent[] {
  return server.sent.map((s) => JSON.parse(s) as Sent);
}

function clientSends(server: FakeServer, message: object): void {
  server.dispatchEvent(new MessageEvent("message", { data: JSON.stringify(message) }));
}

async function replyTo(server: FakeServer, id: number): Promise<Sent> {
  return vi.waitFor(() => {
    const reply = sent(server).find((m) => m.id === id);
    if (!reply) throw new Error(`no reply to ${id} yet`);
    return reply;
  });
}

// Opens a tab with the commands a client would send, on the connection that asked, and answers
// with what each command replied.
const openTabHost: EngineHost = {
  createCdpCommandExtension: () => async (ctx, req) => {
    if (req.method !== "Kitesurf.openTab") return { handled: false };
    const params = { url: "about:blank" };
    const created = await ctx.dispatch({ id: -1, method: "Target.createTarget", params });
    if (!("result" in created) || !isRecord(created.result)) return { handled: true, result: {} };
    const targetId = String(created.result.targetId);
    const attach = { targetId, flatten: true };
    const attached = await ctx.dispatch({
      id: -2,
      method: "Target.attachToTarget",
      params: attach,
    });
    return { handled: true, result: { created, attached } };
  },
};

describe("a command extension's ctx.dispatch", () => {
  it("runs commands on the extension's connection, and the client gets their events", async () => {
    const server = fakeServer();
    await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
      undefined,
      { host: openTabHost },
    );
    clientSends(server, { id: 1, method: "Kitesurf.openTab" });
    const { result } = await replyTo(server, 1);
    const { created, attached } = result as Record<string, Sent>;
    const targetId = (created?.result as { targetId: string }).targetId;
    const sessionId = (attached?.result as { sessionId: string }).sessionId;
    expect(created?.id).toBe(-1);
    expect(createdTargetIds(server)).toContain(targetId);
    expect(sent(server)).toContainEqual(
      expect.objectContaining({
        method: "Target.attachedToTarget",
        params: expect.objectContaining({
          sessionId,
          targetInfo: expect.objectContaining({ targetId, attached: true }),
        }),
      }),
    );
    // The replies went to the extension alone, and the tab is the connection's own: its client
    // lists it as attached.
    expect(sent(server).filter((m) => m.id !== undefined && m.id < 0)).toEqual([]);
    clientSends(server, { id: 2, method: "Target.getTargets" });
    expect((await replyTo(server, 2)).result).toEqual({
      targetInfos: expect.arrayContaining([expect.objectContaining({ targetId, attached: true })]),
    });
  });

  it("works the same when an embedder drives the session in-process", async () => {
    const server = fakeServer();
    let send: ((req: CdpRequest) => Promise<CdpResponse>) | undefined;
    await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
      undefined,
      { host: openTabHost, onDispatch: (fn) => (send = fn) },
    );
    const parsed = parseCdpRequest(JSON.stringify({ id: 1, method: "Kitesurf.openTab" }));
    if (!parsed.ok || !send) throw new Error("no in-process session");
    const reply = await send(parsed.request);
    const { attached } = (reply as { result: Record<string, Sent> }).result;
    const sessionId = (attached?.result as { sessionId: string }).sessionId;
    expect(sent(server)).toContainEqual(
      expect.objectContaining({
        method: "Target.attachedToTarget",
        params: expect.objectContaining({ sessionId }),
      }),
    );
  });

  it.each([
    ["the client", { id: 1, method: "Browser.close" }],
    ["ctx.dispatch", { id: 1, method: "Kitesurf.closeBrowser" }],
  ])("closes the socket after a Browser.close from %s", async (_, command) => {
    const server = fakeServer();
    const host: EngineHost = {
      createCdpCommandExtension: () => async (ctx, req) => {
        if (req.method !== "Kitesurf.closeBrowser") return { handled: false };
        return { handled: true, result: await ctx.dispatch({ id: -1, method: "Browser.close" }) };
      },
    };
    await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
      undefined,
      { host },
    );
    clientSends(server, command);
    await vi.waitFor(() =>
      expect(server.closes).toEqual([{ code: 1000, reason: "Browser.close" }]),
    );
  });

  it("leaves the idle deadline to the client's own messages", async () => {
    vi.useFakeTimers();
    const server = fakeServer();
    const host: EngineHost = {
      createCdpCommandExtension: () => async (ctx, req) => {
        if (req.method !== "Kitesurf.keepBusy") return { handled: false };
        void (async () => {
          for (let id = -1; id >= -6; id--) {
            await new Promise((resolve) => setTimeout(resolve, 300));
            await ctx.dispatch({ id, method: "Target.getTargets" });
          }
        })();
        return { handled: true, result: {} };
      },
    };
    await handleWebSocket(
      new Request("https://x/devtools/browser?ksIdleMs=1000"),
      {} as Env,
      createExecutionContext(),
      undefined,
      { host },
    );
    clientSends(server, { id: 1, method: "Kitesurf.keepBusy" });
    await vi.advanceTimersByTimeAsync(1_500);
    expect(server.closes).toHaveLength(1);
    expect(server.closes[0]?.reason).toMatch(/idle for 1000 ms/);
  });
});

describe("Target.attachToTarget", () => {
  // Chrome sends attachedToTarget on the session that asked. Playwright's newCDPSession asks from
  // a separate browser session, and treats an unscoped event as the root session seeing the page
  // a second time ("Duplicate target").
  it("sends attachedToTarget on the session that sent the command", async () => {
    const server = fakeServer();
    await handleWebSocket(
      new Request("https://x/devtools/browser"),
      {} as Env,
      createExecutionContext(),
    );
    clientSends(server, { id: 1, method: "Target.attachToBrowserTarget" });
    const browserSession = ((await replyTo(server, 1)).result as { sessionId: string }).sessionId;
    clientSends(server, { id: 2, method: "Target.createTarget", params: { url: "about:blank" } });
    const { targetId } = (await replyTo(server, 2)).result as { targetId: string };
    clientSends(server, {
      id: 3,
      sessionId: browserSession,
      method: "Target.attachToTarget",
      params: { targetId, flatten: true },
    });
    const pageSession = ((await replyTo(server, 3)).result as { sessionId: string }).sessionId;
    const attached = sent(server).filter(
      (m) =>
        m.method === "Target.attachedToTarget" &&
        (m.params as { sessionId?: string } | undefined)?.sessionId === pageSession,
    );
    expect(attached).toEqual([expect.objectContaining({ sessionId: browserSession })]);
  });
});
