// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// A host's command extension opens a tab through ctx.dispatch (command-extension-engine.mjs): the
// tab, its session and its events belong to the client that asked, as if it had sent them.

import { env } from "cloudflare:test";
import { vi } from "vitest";

import { upgradedSocket } from "./connect";
import { expect, test } from "./harness";

const FIXTURE = "http://127.0.0.1:8787/__fixtures/bench-static.html";

interface Message {
  id?: number;
  method?: string;
  sessionId?: string;
  params?: Record<string, unknown>;
  result?: Record<string, unknown>;
}

async function connect() {
  const resp = await env.ENGINE_COMMAND_EXTENSION.fetch("https://ks.invalid/devtools/browser", {
    headers: { Upgrade: "websocket" },
  });
  const ws = upgradedSocket(resp);
  if (!ws) throw new Error(`no webSocket on /devtools/browser (status ${resp.status})`);
  ws.accept();
  const received: Message[] = [];
  ws.addEventListener("message", (ev: { data: string | ArrayBuffer }) => {
    const data = typeof ev.data === "string" ? ev.data : new TextDecoder().decode(ev.data);
    received.push(JSON.parse(data) as Message);
  });
  const reply = (id: number): Promise<Message> =>
    vi.waitFor(
      () => {
        const message = received.find((m) => m.id === id);
        if (!message) throw new Error(`no reply to ${id}`);
        return message;
      },
      { timeout: 30_000, interval: 20 },
    );
  const send = (message: object) => ws.send(JSON.stringify(message));
  return { ws, received, reply, send };
}

test("an extension's tab is the client's: its events, its session and its page", async () => {
  const { ws, received, reply, send } = await connect();
  try {
    send({ id: 1, method: "Kitesurf.openFixtureTab", params: { url: FIXTURE } });
    const opened = await reply(1);
    expect(opened).not.toHaveProperty("error");
    const { targetId, sessionId, ids } = opened.result as {
      targetId: string;
      sessionId: string;
      ids: number[];
    };
    expect(ids).toHaveLength(4);

    expect(received).toContainEqual(
      expect.objectContaining({
        method: "Target.attachedToTarget",
        params: expect.objectContaining({
          sessionId,
          targetInfo: expect.objectContaining({ targetId, type: "page" }),
        }),
      }),
    );
    // The extension, not the client, enabled the Page domain on this session; its events still
    // reach the client, and the extension's own replies do not.
    await vi.waitFor(() =>
      expect(received).toContainEqual(
        expect.objectContaining({ method: "Page.loadEventFired", sessionId }),
      ),
    );
    expect(received.filter((m) => m.id !== undefined && ids.includes(m.id))).toEqual([]);

    send({
      id: 2,
      method: "Runtime.evaluate",
      params: { expression: "document.title", returnByValue: true },
      sessionId,
    });
    expect((await reply(2)).result).toMatchObject({ result: { value: "bench static" } });
    send({ id: 3, method: "Target.getTargets" });
    expect((await reply(3)).result?.targetInfos).toContainEqual(
      expect.objectContaining({ targetId, url: FIXTURE, attached: true }),
    );
  } finally {
    ws.close();
  }
});

test("RPC applications retain their own DOM and run module code without Boa", async () => {
  using first = await env.ENGINE_COMMAND_EXTENSION.openApplication();
  using second = await env.ENGINE_COMMAND_EXTENSION.openApplication();
  expect(await first.append("one")).toEqual({ value: "one", blocks: 0 });
  expect(await second.append("other")).toEqual({ value: "other", blocks: 0 });
  expect(await first.append(" two")).toEqual({ value: "one two", blocks: 0 });
});
