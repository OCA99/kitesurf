// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { beforeEach, expect, it, vi } from "vitest";
import type { AuthScrollInfoSnapshot } from "../src/state.js";

const mockState = vi.hoisted(() => ({
  htmlId: 1,
  nextScrollable: -1,
  scrollInfos: new Map<number, Partial<AuthScrollInfoSnapshot>>(),
  cbInfos: new Map<number, Partial<AuthScrollInfoSnapshot>>(),
  domNodeScrollInfoCalls: [] as number[],
  cbCalls: [] as number[],
  setNodeScrollOffsetCalls: [] as Array<[number, number, number]>,
  viewportScrollCalls: [] as Array<[number, number]>,
  offsetResult: null as { x: number; y: number } | null,
  damageCalls: [] as number[],
  mutationCalls: [] as string[],
  nodeForCalls: [] as number[],
  nodeForResult: null as { _id: number } | null,
  elementScrollEvents: [] as string[],
}));

vi.mock("../src/mutations/seq.js", () => ({
  bumpMutationSeq: (hint?: string) => {
    mockState.mutationCalls.push(String(hint));
  },
  markDamageNode: (nodeId: number) => {
    mockState.damageCalls.push(nodeId);
  },
}));

vi.mock("../src/events/dispatch.js", () => ({
  dispatchTrustedEvent: (_target: unknown, event: { type?: string }) => {
    mockState.elementScrollEvents.push(String(event?.type ?? ""));
    return true;
  },
  dispatchTrustedOnKey: () => true,
}));

vi.mock("../src/state.js", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/state.js")>();
  return {
    ...actual,
    get opts() {
      return {
        getScrollInfoByAuthId: (nodeId: number) => {
          mockState.cbCalls.push(nodeId);
          return (mockState.cbInfos.get(nodeId) as AuthScrollInfoSnapshot | undefined) ?? null;
        },
        getScrollOffset: () => ({ x: 0, y: 0 }),
        setWheelScrollOffset: (x: number, y: number) => {
          mockState.viewportScrollCalls.push([x, y]);
          return { x, y };
        },
      };
    },
    get dom() {
      return {
        querySelector: (sel: string) => (sel === "html" ? mockState.htmlId : -1),
        parentId: () => -1,
        nextWheelScrollable: () => mockState.nextScrollable,
        nodeScrollInfo: (nodeId: number) => {
          mockState.domNodeScrollInfoCalls.push(nodeId);
          return mockState.scrollInfos.get(nodeId) ?? null;
        },
        setNodeScrollOffset: (nodeId: number, x: number, y: number) => {
          mockState.setNodeScrollOffsetCalls.push([nodeId, x, y]);
          return mockState.offsetResult ?? { x, y };
        },
      };
    },
    nodeFor: (nodeId: number) => {
      mockState.nodeForCalls.push(nodeId);
      return mockState.nodeForResult;
    },
    markDamageNode: () => {},
    bumpMutationSeq: () => {},
  };
});

import { nodeScrollInfoSafe, scrollByWheel } from "../src/layout/scroll.js";

beforeEach(() => {
  mockState.nextScrollable = -1;
  mockState.scrollInfos.clear();
  mockState.cbInfos.clear();
  mockState.domNodeScrollInfoCalls.length = 0;
  mockState.cbCalls.length = 0;
  mockState.setNodeScrollOffsetCalls.length = 0;
  mockState.viewportScrollCalls.length = 0;
  mockState.offsetResult = null;
  mockState.damageCalls.length = 0;
  mockState.mutationCalls.length = 0;
  mockState.nodeForCalls.length = 0;
  mockState.nodeForResult = null;
  mockState.elementScrollEvents.length = 0;
});

it("nodeScrollInfoSafe avoids a second wasm nodeScrollInfo when the callback includes offsets", () => {
  mockState.cbInfos.set(10, { scrollTop: 12, scrollLeft: 3, scrollHeight: 200, clientHeight: 100 });
  const info = nodeScrollInfoSafe(10);
  expect(info?.scrollTop).toBe(12);
  expect(info?.scrollLeft).toBe(3);
  expect(mockState.cbCalls).toEqual([10]);
  expect(mockState.domNodeScrollInfoCalls).toEqual([]);
});

it("nodeScrollInfoSafe falls back to dom.nodeScrollInfo when the callback omits offsets", () => {
  mockState.cbInfos.set(11, { scrollHeight: 200, clientHeight: 100 });
  mockState.scrollInfos.set(11, { scrollTop: 45, scrollLeft: 6 });
  const info = nodeScrollInfoSafe(11);
  expect(info?.scrollTop).toBe(45);
  expect(info?.scrollLeft).toBe(6);
  expect(mockState.domNodeScrollInfoCalls).toEqual([11]);
});

it("scrollByWheel skips non-scrollable ancestors and scrolls the viewport directly", () => {
  expect(scrollByWheel(5, 0, 120)).toBe(true);
  expect(mockState.cbCalls).toEqual([]);
  expect(mockState.domNodeScrollInfoCalls).toEqual([]);
  expect(mockState.viewportScrollCalls).toEqual([[0, 120]]);
});

it("scrollByWheel jumps straight to a scrollable container without querying non-scrollable nodes", () => {
  mockState.nextScrollable = 3;
  mockState.cbInfos.set(3, {
    scrollTop: 0,
    scrollLeft: 0,
    scrollWidth: 0,
    scrollHeight: 400,
    userScrollableX: false,
    userScrollableY: true,
    stopScrollChainX: false,
    stopScrollChainY: false,
  });
  expect(scrollByWheel(5, 0, 100)).toBe(true);
  expect(mockState.cbCalls).toEqual([3]);
  expect(mockState.domNodeScrollInfoCalls).toEqual([]);
  expect(mockState.setNodeScrollOffsetCalls).toEqual([[3, 0, 100]]);
  expect(mockState.viewportScrollCalls).toEqual([]);
});

it("scrollNodeByWheel consumes only the movement setNodeScrollOffset reports", () => {
  mockState.nextScrollable = 3;
  mockState.cbInfos.set(3, {
    scrollTop: 0,
    scrollLeft: 0,
    scrollWidth: 0,
    scrollHeight: 100,
    userScrollableX: false,
    userScrollableY: true,
    stopScrollChainX: false,
    stopScrollChainY: false,
  });
  mockState.offsetResult = { x: 0, y: 30 };
  mockState.nodeForResult = { _id: 3 };
  expect(scrollByWheel(5, 0, 50)).toBe(true);
  expect(mockState.setNodeScrollOffsetCalls).toEqual([[3, 0, 50]]);
  expect(mockState.viewportScrollCalls).toEqual([[0, 20]]);
  expect(mockState.damageCalls).toEqual([3]);
  expect(mockState.mutationCalls).toEqual(["paint"]);
  expect(mockState.elementScrollEvents).toEqual(["scroll"]);
});

it("scrollNodeByWheel does not damage or fire scroll when the offset is unchanged", () => {
  mockState.nextScrollable = 3;
  mockState.cbInfos.set(3, {
    scrollTop: 0,
    scrollLeft: 0,
    scrollWidth: 0,
    scrollHeight: 100,
    userScrollableX: false,
    userScrollableY: true,
    stopScrollChainX: false,
    stopScrollChainY: true,
  });
  mockState.offsetResult = { x: 0, y: 0 };
  mockState.nodeForResult = { _id: 3 };
  expect(scrollByWheel(5, 0, 50)).toBe(true);
  expect(mockState.setNodeScrollOffsetCalls).toEqual([[3, 0, 50]]);
  expect(mockState.damageCalls).toEqual([]);
  expect(mockState.mutationCalls).toEqual([]);
  expect(mockState.nodeForCalls).toEqual([]);
  expect(mockState.elementScrollEvents).not.toContain("scroll");
  expect(mockState.viewportScrollCalls).toEqual([]);
});
