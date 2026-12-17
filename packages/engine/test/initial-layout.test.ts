// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { describe, expect, it, vi } from "vitest";
import {
  resolveInitialLayoutAtDcl,
  type InitialLayoutDclGate,
} from "../../page-script/src/initial-layout.ts";

function gate(overrides: Partial<InitialLayoutDclGate> = {}) {
  const state = { critical: false };
  const drain = vi.fn(async () => {});
  const resolve = vi.fn(() => true);
  const value: InitialLayoutDclGate = {
    hasPendingCriticalResources: () => state.critical,
    blockingInflightCount: () => 0,
    drainSettleMicrotasks: drain,
    resolveInitialLayoutOnce: resolve,
    ...overrides,
  };
  return { gate: value, state, drain, resolve };
}

describe("resolveInitialLayoutAtDcl", () => {
  it("resolves layout synchronously when no subresource is in flight", () => {
    const g = gate();
    expect(resolveInitialLayoutAtDcl(g.gate)).toBeNull();
    expect(g.drain).not.toHaveBeenCalled();
    expect(g.resolve).toHaveBeenCalledTimes(1);
  });

  it("drains blocking subresource microtasks before resolving layout", async () => {
    let finishDrain = () => {};
    const pending = new Promise<void>((resolve) => {
      finishDrain = resolve;
    });
    const drain = vi.fn(() => pending);
    const g = gate({
      blockingInflightCount: () => 1,
      drainSettleMicrotasks: drain,
    });
    const wait = resolveInitialLayoutAtDcl(g.gate);
    expect(wait).not.toBeNull();
    expect(drain).toHaveBeenCalledTimes(1);
    expect(g.resolve).not.toHaveBeenCalled();

    finishDrain();
    await wait;
    expect(g.resolve).toHaveBeenCalledTimes(1);
  });

  it("skips layout when a critical resource becomes pending during the drain", async () => {
    let finishDrain = () => {};
    const pending = new Promise<void>((resolve) => {
      finishDrain = resolve;
    });
    const g = gate({
      blockingInflightCount: () => 1,
      drainSettleMicrotasks: vi.fn(() => pending),
    });
    const wait = resolveInitialLayoutAtDcl(g.gate);
    g.state.critical = true;
    finishDrain();
    await wait;
    expect(g.resolve).not.toHaveBeenCalled();
  });

  it("skips both drain and layout when a critical resource is already pending", () => {
    const g = gate({ blockingInflightCount: () => 1 });
    g.state.critical = true;
    expect(resolveInitialLayoutAtDcl(g.gate)).toBeNull();
    expect(g.drain).not.toHaveBeenCalled();
    expect(g.resolve).not.toHaveBeenCalled();
  });
});
