// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Bridge fast paths cross fixed-arity calls, method trampolines, property traps,
// enumeration, indexed access and nested re-entry while Boa's heap grows.

import type { Page } from "@cloudflare/puppeteer";
import { expect, test } from "./harness";
import { setContent } from "./set-content";
import { targetIdForSession } from "./connect";

interface BridgeStats {
  ctxReentryDepth: number;
  ctxReentryMax: number;
  ctxUnchaperoned: number;
  wasmBytes: number;
}

async function bridgeStats(page: Page): Promise<BridgeStats> {
  const session = await page.createCDPSession();
  const targetId = await targetIdForSession(session);
  const stats = await session.send("Kitesurf.getMemoryStats", { targetId });
  await session.detach().catch(() => {});
  const bridge = stats.bridge;
  if (
    !bridge ||
    typeof bridge.ctxReentryDepth !== "number" ||
    typeof bridge.ctxReentryMax !== "number" ||
    typeof bridge.ctxUnchaperoned !== "number"
  ) {
    throw new Error(`no bridge stats in ${JSON.stringify(stats).slice(0, 200)}`);
  }
  return {
    ctxReentryDepth: bridge.ctxReentryDepth,
    ctxReentryMax: bridge.ctxReentryMax,
    ctxUnchaperoned: bridge.ctxUnchaperoned,
    wasmBytes: bridge.swapAlloc.wasmBytes,
  };
}

const V8_HELPERS = `<!doctype html><title>bridge fastpath</title><script>
  window.__v8Call = function (fn, args) {
    switch (args.length) {
      case 0: return fn();
      case 1: return fn(args[0]);
      case 2: return fn(args[0], args[1]);
      case 3: return fn(args[0], args[1], args[2]);
      case 4: return fn(args[0], args[1], args[2], args[3]);
      default: return fn(args[0], args[1], args[2], args[3], args[4]);
    }
  };
  window.__v8CallMethod = function (obj, args) {
    switch (args.length) {
      case 0: return obj.run();
      case 1: return obj.run(args[0]);
      case 2: return obj.run(args[0], args[1]);
      case 3: return obj.run(args[0], args[1], args[2]);
      case 4: return obj.run(args[0], args[1], args[2], args[3]);
      default: return obj.run(args[0], args[1], args[2], args[3], args[4]);
    }
  };
  window.__v8CallFresh3 = function (fn) {
    return fn(-0, { tag: "v8-obj", n: 5 }, Symbol.for("ks.v8"));
  };
  window.__v8CallFresh4 = function (fn) {
    return fn(1, { tag: "v8-obj4", n: 6 }, Symbol.for("ks.v8-4"), "tail");
  };
  window.__v8Lengths = function (fn, obj) {
    return [fn.length, obj.run.length, fn.name === "capture", obj.run.name === "run"].join("|");
  };
  window.__v8Construct = function (Ctor, a, b) {
    const inst = new Ctor(a, b);
    return [inst.a, inst.b, inst.total(), inst instanceof Ctor].join("|");
  };
  window.__v8CallCatch = function (fn, args) {
    try {
      return "ok:" + window.__v8Call(fn, args);
    } catch (e) {
      return "threw:" + e.name + ":" + e.message;
    }
  };
  window.__v8CatchMethod = function (obj, args) {
    try {
      switch (args.length) {
        case 1: return "ok:" + obj.boom(args[0]);
        case 2: return "ok:" + obj.boom(args[0], args[1]);
        default: return "ok:" + obj.boom(args[0], args[1], args[2], args[3]);
      }
    } catch (e) {
      return "threw:" + e.name + ":" + e.message;
    }
  };
  window.__v8SameMethod = function (obj) {
    return obj.m === obj.m;
  };
  window.__v8WhereStrictDetached = function (obj, x) {
    "use strict";
    const m = obj.where;
    return m(x);
  };
  window.__v8WhereSloppyDetached = function (obj, x) {
    const m = obj.where;
    return m(x);
  };
  window.__v8WhereCommaDetached = function (obj, x) {
    return (0, obj.where)(x);
  };
  window.__v8WhereCall = function (obj, recv, x) {
    return obj.where.call(recv, x);
  };
  window.__v8WhereApply = function (obj, recv, x) {
    return obj.where.apply(recv, [x]);
  };
  window.__v8WhereCallFresh = function (obj, x) {
    return obj.where.call({ tag: "v8-other", base: 900 }, x);
  };
  window.__v8WhereCallNull = function (obj, x) {
    return obj.where.call(null, x);
  };
  window.__v8SameAsCall = function (obj, recv, arg) {
    return obj.sameAs.call(recv, arg);
  };
  window.__v8GrabMethod = function (obj) {
    const first = obj.m;
    window.__stashedMethod = first;
    return [obj.m === first, first(1), first.name, first.length].join("|");
  };
  window.__v8AfterSwap = function (obj) {
    const fresh = obj.m;
    const stashed = window.__stashedMethod;
    return [
      fresh === obj.m,
      fresh(2),
      stashed(3),
      stashed === fresh,
      fresh.name,
      fresh.length,
    ].join("|");
  };
  window.__v8AssignMethodFromV8 = function (obj) {
    obj.m = obj.second;
    const m = obj.m;
    return [m === obj.m, m(4), m.name, m.length].join("|");
  };
  window.__v8ReadOwn = function (obj) {
    return [obj.num, obj.str, obj.flag, obj.nested.n, obj.nested.label].join("|");
  };
  window.__v8WriteOwn = function (obj) {
    obj.num = 9.25;
    obj.str = "changed";
    obj.flag = false;
    obj.nested.n = 42;
    obj.added = "new";
    return [obj.num, obj.str, obj.flag, obj.nested.n, obj.added].join("|");
  };
  window.__v8Inherited = function (obj) {
    obj.inherited = "own";
    return [obj.inherited, "inherited" in obj, "missing" in obj, "name" in obj].join("|");
  };
  window.__v8Delete = function (obj) {
    const removed = delete obj.gone;
    const fixed = Reflect.deleteProperty(obj, "fixed");
    return [removed, fixed, "gone" in obj, "fixed" in obj, obj.fixed].join("|");
  };
  window.__v8Getters = function (proto, child, other) {
    const direct = child.who;
    const viaReflect = Reflect.get(proto, "who", child);
    const setResult = Reflect.set(proto, "who", "via-reflect", child);
    const childAfter = child.name;
    const otherSet = Reflect.set(proto, "who", "other-set", other);
    const otherAfter = other.name;
    other.who = "direct-set";
    const otherAfterDirect = other.name;
    const v8Receiver = Reflect.get(child, "who", { name: "v8-other" });
    return [
      direct,
      viaReflect,
      setResult,
      childAfter,
      otherSet,
      otherAfter,
      otherAfterDirect,
      v8Receiver,
    ].join("|");
  };
  window.__v8Symbols = function (obj, shared, unique) {
    const reads = [
      obj[shared],
      shared in obj,
      obj[unique],
      unique in obj,
      obj[Symbol.for("ks.fresh")],
    ];
    obj[shared] = "shared-updated";
    obj[unique] = "unique-updated";
    obj[Symbol.for("ks.fresh")] = "fresh-updated";
    return [
      reads.join(","),
      obj[shared],
      obj[unique],
      obj[Symbol.for("ks.fresh")],
    ].join("||");
  };
  window.__v8Proto = { inheritedEnum: 1, shadowed: "proto-enumerable" };
  Object.defineProperty(window.__v8Proto, "inheritedHidden", {
    value: 3, enumerable: false, writable: true, configurable: true,
  });
  window.__v8EnumObj = Object.create(window.__v8Proto);
  window.__v8EnumObj.ownA = "a";
  window.__v8EnumObj.ownB = "b";
  window.__v8EnumObj.ownC = "c";
  Object.defineProperty(window.__v8EnumObj, "hiddenOwn", {
    value: "h", enumerable: false, writable: true, configurable: true,
  });
  Object.defineProperty(window.__v8EnumObj, "shadowed", {
    value: "own-hidden", enumerable: false, writable: true, configurable: true,
  });
  Object.defineProperty(window.__v8EnumObj, "acc", {
    enumerable: true,
    configurable: true,
    get: function () { return "acc:" + this.ownA; },
    set: function (v) { this.ownA = String(v); },
  });
  Object.defineProperty(window.__v8EnumObj, Symbol.for("ks.enum.sym"), {
    value: 5, enumerable: true, writable: true, configurable: true,
  });
  window.__v8DeleteTarget = { first: 1, second: 2, third: 3 };
  window.__v8NullProto = Object.create(null);
  window.__v8Defines = {};
  window.__v8ReadDefines = function () {
    const o = window.__v8Defines;
    const dataDesc = Object.getOwnPropertyDescriptor(o, "boaData");
    const accDesc = Object.getOwnPropertyDescriptor(o, "boaAcc");
    const accValue = o.boaAcc;
    o.boaAcc = "set-by-v8";
    return [
      o.boaData,
      dataDesc && dataDesc.value,
      dataDesc && dataDesc.enumerable,
      dataDesc && dataDesc.configurable,
      dataDesc && dataDesc.writable,
      accValue,
      accDesc && typeof accDesc.get,
      accDesc && typeof accDesc.set,
      accDesc && accDesc.enumerable,
    ].join("|");
  };
  window.__v8Arrays = (function () {
    const arr = [100, 200, 300];
    arr.tag = "v8-array";
    return {
      f32: new Float32Array([1.5, -2.25, 0, 3.125]),
      i32: new Int32Array([10, -20, 30, 2147483647]),
      arr: arr,
    };
  })();
  window.__v8Fround = function (x) { return Math.fround(x); };
  window.__v8ReadIndex = function (which, index) {
    return window.__v8Arrays[which][index];
  };
  window.__v8State = { calls: 0, boaCalls: 0, trace: "", nested: { mark: "seed" } };
  window.__v8Level = function (level, state, boaState, step) {
    const seen = boaState.visits;
    boaState.visits = seen + 1;
    boaState.lastV8 = "v8-" + level;
    state.calls += 1;
    state.trace += "V" + level;
    state.nested.mark = "v8-" + level;
    const downstream = step(level, state, boaState);
    const fromBoaSeen = downstream.seen;
    const label = downstream.label;
    state.trace += ">" + label;
    if (level <= 0) {
      return { done: true, level: level, seen: fromBoaSeen, trace: state.trace, child: null };
    }
    return {
      done: false,
      level: level,
      seen: fromBoaSeen,
      trace: state.trace,
      child: downstream.next,
    };
  };
</script>`;

test("V8 calls Boa functions and concise methods with 0 to 5 args", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const isObject = (v: unknown): v is object => typeof v === "object" && v !== null;
    const callV8 = (name: string, ...args: unknown[]): unknown => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      return Reflect.apply(fn, undefined, args);
    };
    const callV8Number = (name: string, ...args: unknown[]): number => {
      const result = callV8(name, ...args);
      if (typeof result !== "number") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    const describe = (v: unknown): string => {
      if (v === null) return "null";
      if (v === undefined) return "undefined";
      if (typeof v === "number") {
        if (v !== v) return "NaN";
        if (v === Infinity) return "Infinity";
        if (v === -Infinity) return "-Infinity";
        if (v === 0 && 1 / v === -Infinity) return "-0";
        return "num:" + String(v);
      }
      if (typeof v === "string") return "str:" + v;
      if (typeof v === "boolean") return "bool:" + String(v);
      if (typeof v === "symbol") {
        const key = Symbol.keyFor(v);
        return "sym:" + (key === undefined ? "unique" : key);
      }
      if (typeof v === "function") return "fn";
      if (isObject(v)) {
        const tag: unknown = Reflect.get(v, "tag");
        const n: unknown = Reflect.get(v, "n");
        return "obj:" + String(tag) + ":" + String(n);
      }
      return typeof v;
    };
    const fnSigs: string[] = [];
    const methodSigs: string[] = [];
    const freshSigs: string[] = [];
    function capture(...args: unknown[]): number {
      fnSigs.push(args.map(describe).join("|"));
      return args.length;
    }
    const methodHost = {
      base: 100,
      run(...args: unknown[]): number {
        methodSigs.push(args.map(describe).join("|"));
        const base: unknown = Reflect.get(this, "base");
        return (typeof base === "number" ? base : -1) + args.length;
      },
    };
    function fresh3(...args: unknown[]): number {
      freshSigs.push(args.map(describe).join("|"));
      return args.length;
    }
    function fresh4(...args: unknown[]): number {
      freshSigs.push(args.map(describe).join("|"));
      return args.length;
    }
    const specs: unknown[][] = [
      [],
      [-0],
      [Number.NaN, Infinity],
      ["text", true, null],
      [undefined, { tag: "marker", n: 5 }, Symbol.for("ks.arg"), 2.5],
      [1, 2, 3, 4, 5],
    ];
    const fnReturns: number[] = [];
    const methodReturns: number[] = [];
    for (const args of specs) {
      fnReturns.push(callV8Number("__v8Call", capture, args));
      methodReturns.push(callV8Number("__v8CallMethod", methodHost, args));
    }
    return {
      fnSigs,
      methodSigs,
      fnReturns,
      methodReturns,
      fresh3: callV8Number("__v8CallFresh3", fresh3),
      fresh4: callV8Number("__v8CallFresh4", fresh4),
      freshSigs,
    };
  });
  expect(out.fnSigs).toEqual([
    "",
    "-0",
    "NaN|Infinity",
    "str:text|bool:true|null",
    "undefined|obj:marker:5|sym:ks.arg|num:2.5",
    "num:1|num:2|num:3|num:4|num:5",
  ]);
  expect(out.methodSigs).toEqual(out.fnSigs);
  expect(out.fnReturns).toEqual([0, 1, 2, 3, 4, 5]);
  expect(out.methodReturns).toEqual([100, 101, 102, 103, 104, 105]);
  expect(out.fresh3).toBe(3);
  expect(out.fresh4).toBe(4);
  expect(out.freshSigs).toEqual([
    "-0|obj:v8-obj:5|sym:ks.v8",
    "num:1|obj:v8-obj4:6|sym:ks.v8-4|str:tail",
  ]);
});

test("wrapped Boa callables keep length 0 and construct through Boa", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const callV8String = (name: string, ...args: unknown[]): string => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      const result: unknown = Reflect.apply(fn, undefined, args);
      if (typeof result !== "string") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    function capture(...args: unknown[]): number {
      return args.length;
    }
    const methodHost = {
      base: 100,
      run(...args: unknown[]): number {
        return args.length;
      },
    };
    class BoaCtor {
      constructor(a: number, b: number) {
        Reflect.set(this, "a", a);
        Reflect.set(this, "b", b);
      }
      total(): number {
        const a: unknown = Reflect.get(this, "a");
        const b: unknown = Reflect.get(this, "b");
        return (typeof a === "number" ? a : 0) + (typeof b === "number" ? b : 0);
      }
    }
    return {
      lengths: callV8String("__v8Lengths", capture, methodHost),
      constructed: callV8String("__v8Construct", BoaCtor, 10, 32),
    };
  });
  expect(out.lengths, "arity dispatch must not inflate wrapper length").toBe("0|0|true|true");
  expect(out.constructed, "new BoaCtor(10, 32) runs Boa [[Construct]]").toBe(
    "10|32|42|true",
  );
});

test("errors from Boa functions and methods propagate across the bridge", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const callV8 = (name: string, ...args: unknown[]): unknown => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      return Reflect.apply(fn, undefined, args);
    };
    const callV8String = (name: string, ...args: unknown[]): string => {
      const result = callV8(name, ...args);
      if (typeof result !== "string") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    function thrower(a: number, b: number): number {
      "use strict";
      throw new RangeError("boom:" + (a + b));
    }
    const throwHost = {
      boom(a: number, b: number): number {
        throw new TypeError("mboom:" + (a + b));
      },
    };
    const fixed = callV8String("__v8CallCatch", thrower, [1, 2]);
    const variadic = callV8String("__v8CallCatch", thrower, [1, 2, 3, 4]);
    const method = callV8String("__v8CatchMethod", throwHost, [1, 2]);
    let caughtInBoa = "none";
    try {
      callV8("__v8Call", thrower, [1, 2]);
    } catch (error) {
      const name: unknown =
        typeof error === "object" && error !== null ? Reflect.get(error, "name") : undefined;
      const message: unknown =
        typeof error === "object" && error !== null ? Reflect.get(error, "message") : undefined;
      caughtInBoa = String(name) + ":" + String(message);
    }
    return { fixed, variadic, method, caughtInBoa };
  });
  expect(out.fixed).toBe("threw:RangeError:boom:3");
  expect(out.variadic).toBe("threw:RangeError:boom:3");
  expect(out.method).toBe("threw:TypeError:mboom:3");
  expect(out.caughtInBoa).toBe("RangeError:boom:3");
});

test("method trampolines bind the right receiver and keep identity", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const callV8 = (name: string, ...args: unknown[]): unknown => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      return Reflect.apply(fn, undefined, args);
    };
    const callV8String = (name: string, ...args: unknown[]): string => {
      const result = callV8(name, ...args);
      if (typeof result !== "string") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    const callV8Boolean = (name: string, ...args: unknown[]): boolean => {
      const result = callV8(name, ...args);
      if (typeof result !== "boolean") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    class BoaReceiver {
      constructor(tag: string, base: number) {
        Reflect.set(this, "tag", tag);
        Reflect.set(this, "base", base);
      }
      where(x: number): string {
        if (Object.is(this, null)) return "null:" + x;
        const tag: unknown = Reflect.get(this, "tag");
        const base: unknown = Reflect.get(this, "base");
        return String(tag) + ":" + String(typeof base === "number" ? base + x : NaN);
      }
      sameAs(other: unknown): boolean {
        return Object.is(this, other);
      }
      m(...args: number[]): string {
        return this.label("m", args[0]);
      }
      second(...args: number[]): string {
        return this.label("second", args[0]);
      }
      label(kind: string, x: unknown): string {
        const tag: unknown = Reflect.get(this, "tag");
        return String(tag) + ":" + kind + ":" + String(x);
      }
      swapMethod(): void {
        const replacement: unknown = Reflect.get(this, "second");
        Reflect.set(this, "m", replacement);
      }
    }
    const obj = new BoaReceiver("obj", 100);
    const other = new BoaReceiver("other", 500);
    const hm = new BoaReceiver("hm", 1);
    const grabSame = callV8String("__v8GrabMethod", hm);
    hm.swapMethod();
    return {
      sameMethod: callV8Boolean("__v8SameMethod", hm),
      strictDetached: callV8String("__v8WhereStrictDetached", obj, 7),
      sloppyDetached: callV8String("__v8WhereSloppyDetached", obj, 7),
      commaDetached: callV8String("__v8WhereCommaDetached", obj, 7),
      callOther: callV8String("__v8WhereCall", obj, other, 7),
      applyOther: callV8String("__v8WhereApply", obj, other, 7),
      callFreshOther: callV8String("__v8WhereCallFresh", obj, 7),
      callNull: callV8String("__v8WhereCallNull", obj, 7),
      identitySelf: callV8Boolean("__v8SameAsCall", obj, obj, obj),
      identityOther: callV8Boolean("__v8SameAsCall", obj, other, other),
      identityNull: callV8Boolean("__v8SameAsCall", obj, null, obj),
      grabSame,
      afterSwap: callV8String("__v8AfterSwap", hm),
      reassigned: callV8String("__v8AssignMethodFromV8", new BoaReceiver("hv", 1)),
    };
  });
  expect(out.sameMethod, "repeated method reads share one wrapper").toBe(true);
  expect(out.strictDetached).toBe("obj:107");
  expect(out.sloppyDetached).toBe("obj:107");
  expect(out.commaDetached).toBe("obj:107");
  expect(out.callOther).toBe("other:507");
  expect(out.applyOther).toBe("other:507");
  expect(out.callFreshOther).toBe("v8-other:907");
  expect(out.callNull, "call(null) forwards null, not the bound receiver").toBe("null:7");
  expect(out.identitySelf).toBe(true);
  expect(out.identityOther).toBe(true);
  expect(out.identityNull).toBe(false);
  expect(out.grabSame).toBe("true|hm:m:1|m|0");
  expect(out.afterSwap, "overwriting method keeps the old trampoline valid").toBe(
    "true|hm:second:2|hm:m:3|false|second|0",
  );
  expect(out.reassigned).toBe("true|hv:second:4|second|0");
});

test("V8 reads and writes Boa object properties through the proxy traps", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const callV8 = (name: string, ...args: unknown[]): unknown => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      return Reflect.apply(fn, undefined, args);
    };
    const callV8String = (name: string, ...args: unknown[]): string => {
      const result = callV8(name, ...args);
      if (typeof result !== "string") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    class BoaBase {
      constructor(name: string) {
        Reflect.set(this, "name", name);
      }
      get who(): string {
        const name: unknown = Reflect.get(this, "name");
        return typeof name === "string" ? name : "?";
      }
      set who(value: string) {
        Reflect.set(this, "name", value);
      }
    }
    Object.defineProperty(BoaBase.prototype, "inherited", {
      value: "from-proto",
      writable: true,
      enumerable: true,
      configurable: true,
    });
    const target: Record<string, unknown> = {
      num: 3.5,
      str: "hello",
      flag: true,
      nested: { n: 1, label: "inner" },
      gone: "soon",
    };
    Object.defineProperty(target, "fixed", {
      value: "stay",
      writable: true,
      enumerable: true,
      configurable: false,
    });
    const readOwn = callV8String("__v8ReadOwn", target);
    const writeOwn = callV8String("__v8WriteOwn", target);
    const nested: unknown = Reflect.get(target, "nested");
    const nestedN: unknown =
      typeof nested === "object" && nested !== null ? Reflect.get(nested, "n") : undefined;
    const afterWrite = [
      Reflect.get(target, "num"),
      Reflect.get(target, "str"),
      Reflect.get(target, "flag"),
      nestedN,
      Reflect.get(target, "added"),
    ].join("|");
    const child = new BoaBase("child");
    const other = new BoaBase("other");
    const inherited = callV8String("__v8Inherited", child);
    const childOwnInherited = Object.prototype.hasOwnProperty.call(child, "inherited");
    const protoInherited = Reflect.get(BoaBase.prototype, "inherited");
    const deleted = callV8String("__v8Delete", target);
    const proto = Object.getPrototypeOf(child);
    const getters = callV8String("__v8Getters", proto, child, other);
    const childName = Reflect.get(child, "name");
    const otherName = Reflect.get(other, "name");
    const protoName = Reflect.get(proto, "name");
    const shared = Symbol.for("ks.shared");
    const unique = Symbol("ks.unique");
    Reflect.set(target, shared, "shared-val");
    Reflect.set(target, unique, "unique-val");
    Reflect.set(target, Symbol.for("ks.fresh"), "fresh-sym");
    const symbols = callV8String("__v8Symbols", target, shared, unique);
    const sharedAfter = Reflect.get(target, shared);
    const uniqueAfter = Reflect.get(target, unique);
    const freshAfter = Reflect.get(target, Symbol.for("ks.fresh"));
    return {
      readOwn,
      writeOwn,
      afterWrite,
      inherited,
      childOwnInherited,
      protoInherited,
      deleted,
      getters,
      childName,
      otherName,
      protoName,
      symbols,
      sharedAfter,
      uniqueAfter,
      freshAfter,
    };
  });
  expect(out.readOwn).toBe("3.5|hello|true|1|inner");
  expect(out.writeOwn).toBe("9.25|changed|false|42|new");
  expect(out.afterWrite).toBe("9.25|changed|false|42|new");
  expect(out.inherited).toBe("own|true|false|true");
  expect(out.childOwnInherited, "writing inherited data creates an own property").toBe(true);
  expect(out.protoInherited).toBe("from-proto");
  expect(out.deleted).toBe("true|false|false|true|stay");
  expect(out.getters).toBe(
    "child|child|true|via-reflect|true|other-set|direct-set|v8-other",
  );
  expect(out.childName).toBe("via-reflect");
  expect(out.otherName).toBe("direct-set");
  expect(out.protoName === undefined, "explicit receiver setter never writes the proto").toBe(true);
  expect(out.symbols).toBe(
    "shared-val,true,unique-val,true,fresh-sym||shared-updated||unique-updated||fresh-updated",
  );
  expect(out.sharedAfter).toBe("shared-updated");
  expect(out.uniqueAfter).toBe("unique-updated");
  expect(out.freshAfter).toBe("fresh-updated");
});

test("Boa enumerates V8 objects, descriptors, prototypes and mid-loop deletes", async ({
  page,
}) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const isObject = (v: unknown): v is object => typeof v === "object" && v !== null;
    const callV8String = (name: string, ...args: unknown[]): string => {
      const fn: unknown = Reflect.get(globalThis, name);
      if (typeof fn !== "function") throw new Error(`missing V8 helper ${name}`);
      const result: unknown = Reflect.apply(fn, undefined, args);
      if (typeof result !== "string") throw new Error(`${name} returned ${typeof result}`);
      return result;
    };
    const enumObj: unknown = Reflect.get(globalThis, "__v8EnumObj");
    const v8Proto: unknown = Reflect.get(globalThis, "__v8Proto");
    const deleteTarget: unknown = Reflect.get(globalThis, "__v8DeleteTarget");
    const nullProto: unknown = Reflect.get(globalThis, "__v8NullProto");
    const defines: unknown = Reflect.get(globalThis, "__v8Defines");
    if (
      !isObject(enumObj) ||
      !isObject(v8Proto) ||
      !isObject(deleteTarget) ||
      !isObject(nullProto) ||
      !isObject(defines)
    ) {
      throw new Error("missing V8 enumeration fixtures");
    }
    const forIn: string[] = [];
    for (const key in enumObj) forIn.push(key);
    const objectKeys = Object.keys(enumObj);
    const derived: Record<string, unknown> = Object.create(v8Proto);
    Reflect.set(derived, "own", 1);
    Object.defineProperty(derived, "shadowed", {
      value: "own-hidden",
      enumerable: false,
      writable: true,
      configurable: true,
    });
    const derivedForIn: string[] = [];
    for (const key in derived) derivedForIn.push(key);
    const derivedKeys = Object.keys(derived);
    const deleteSeen: string[] = [];
    let deleteSecond = false;
    for (const key in deleteTarget) {
      deleteSeen.push(key);
      if (key === "first") deleteSecond = Reflect.deleteProperty(deleteTarget, "second");
    }
    const deleteKeysAfter = Object.keys(deleteTarget);
    const fieldDesc = (desc: unknown): string => {
      if (!isObject(desc)) return "none";
      const fields: string[] = [];
      if ("value" in desc) fields.push("value=" + String(Reflect.get(desc, "value")));
      if ("writable" in desc) fields.push("writable=" + String(Reflect.get(desc, "writable")));
      if ("enumerable" in desc) {
        fields.push("enumerable=" + String(Reflect.get(desc, "enumerable")));
      }
      if ("configurable" in desc) {
        fields.push("configurable=" + String(Reflect.get(desc, "configurable")));
      }
      const get: unknown = Reflect.get(desc, "get");
      const set: unknown = Reflect.get(desc, "set");
      if (typeof get === "function") fields.push("get=fn");
      if (typeof set === "function") fields.push("set=fn");
      return fields.join(",");
    };
    const ownADesc = fieldDesc(Object.getOwnPropertyDescriptor(enumObj, "ownA"));
    const hiddenDesc = fieldDesc(Object.getOwnPropertyDescriptor(enumObj, "hiddenOwn"));
    const accDesc = fieldDesc(Object.getOwnPropertyDescriptor(enumObj, "acc"));
    const missingDesc = fieldDesc(Object.getOwnPropertyDescriptor(enumObj, "missing"));
    const protoDesc = fieldDesc(Object.getOwnPropertyDescriptor(enumObj, "shadowed"));
    const protoMatches = Object.getPrototypeOf(enumObj) === v8Proto;
    const protoOfProtoMatches = Object.getPrototypeOf(v8Proto) === Object.prototype;
    const nullProtoMatches = Object.getPrototypeOf(nullProto) === null;
    Object.defineProperty(defines, "boaData", {
      value: 17,
      writable: true,
      enumerable: true,
      configurable: true,
    });
    let setterSaw = "none";
    Object.defineProperty(defines, "boaAcc", {
      enumerable: true,
      configurable: true,
      get() {
        return "boa-get";
      },
      set(v: unknown) {
        setterSaw = String(v);
      },
    });
    const v8Defines = callV8String("__v8ReadDefines");
    const boaDataDesc = fieldDesc(Object.getOwnPropertyDescriptor(defines, "boaData"));
    const boaAccDesc = fieldDesc(Object.getOwnPropertyDescriptor(defines, "boaAcc"));
    return {
      forIn,
      objectKeys,
      derivedForIn,
      derivedKeys,
      deleteSeen,
      deleteSecond,
      deleteKeysAfter,
      ownADesc,
      hiddenDesc,
      accDesc,
      missingDesc,
      protoDesc,
      protoMatches,
      protoOfProtoMatches,
      nullProtoMatches,
      v8Defines,
      boaDataDesc,
      boaAccDesc,
      setterSaw,
    };
  });
  expect(out.forIn.slice(0, 4)).toEqual(["ownA", "ownB", "ownC", "acc"]);
  expect(out.forIn).not.toContain("hiddenOwn");
  expect(out.forIn).not.toContain("inheritedHidden");
  expect(out.forIn).not.toContain("shadowed");
  expect(out.objectKeys).toEqual(["ownA", "ownB", "ownC", "acc"]);
  expect(out.derivedForIn, "shadowing own hidden key and inherited V8 key").toEqual([
    "own",
    "inheritedEnum",
  ]);
  expect(out.derivedKeys).toEqual(["own"]);
  expect(out.deleteSeen).toEqual(["first", "third"]);
  expect(out.deleteSecond).toBe(true);
  expect(out.deleteKeysAfter).toEqual(["first", "third"]);
  expect(out.ownADesc).toBe("value=a,writable=true,enumerable=true,configurable=true");
  expect(out.hiddenDesc).toBe("value=h,writable=true,enumerable=false,configurable=true");
  expect(out.accDesc).toBe("enumerable=true,configurable=true,get=fn,set=fn");
  expect(out.missingDesc).toBe("none");
  expect(out.protoDesc).toBe("value=own-hidden,writable=true,enumerable=false,configurable=true");
  expect(out.protoMatches).toBe(true);
  expect(out.protoOfProtoMatches).toBe(true);
  expect(out.nullProtoMatches).toBe(true);
  expect(out.v8Defines).toBe("17|17|true|true|true|boa-get|function|function|true");
  expect(out.boaDataDesc).toBe("value=17,writable=true,enumerable=true,configurable=true");
  expect(out.boaAccDesc).toBe("enumerable=true,configurable=true,get=fn,set=fn");
  expect(out.setterSaw).toBe("set-by-v8");
});

test("Boa reads and writes V8 typed arrays and arrays by index", async ({ page }) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const out = await page.evaluate(() => {
    const isObject = (v: unknown): v is object => typeof v === "object" && v !== null;
    const readIndex: unknown = Reflect.get(globalThis, "__v8ReadIndex");
    const fround: unknown = Reflect.get(globalThis, "__v8Fround");
    if (typeof readIndex !== "function" || typeof fround !== "function") {
      throw new Error("missing V8 index helpers");
    }
    const read = (o: object, k: PropertyKey): unknown => Reflect.get(o, k);
    const write = (o: object, k: PropertyKey, v: unknown): boolean => Reflect.set(o, k, v);
    const numberAt = (o: object, k: PropertyKey): number => {
      const v = read(o, k);
      if (typeof v !== "number") throw new Error(`expected number at ${String(k)}`);
      return v;
    };
    const isUndefined = (o: object, k: PropertyKey): boolean => read(o, k) === undefined;
    const arrays: unknown = Reflect.get(globalThis, "__v8Arrays");
    if (!isObject(arrays)) throw new Error("missing __v8Arrays");
    const f32 = read(arrays, "f32");
    const i32 = read(arrays, "i32");
    const arr = read(arrays, "arr");
    if (!isObject(f32) || !isObject(i32) || !isObject(arr)) throw new Error("missing arrays");
    const f32Initial = [
      numberAt(f32, 0),
      numberAt(f32, 1),
      numberAt(f32, 2),
      numberAt(f32, 3),
      numberAt(f32, "length"),
    ];
    const f32NegBefore = isUndefined(f32, -1);
    const f32Oob = isUndefined(f32, 99);
    const wroteF32Zero = write(f32, 0, 0.1);
    const f32Zero = numberAt(f32, 0);
    const expectedZero: unknown = Reflect.apply(fround, undefined, [0.1]);
    const f32ZeroV8: unknown = Reflect.apply(readIndex, undefined, ["f32", 0]);
    const f32ZeroRoundTrips =
      typeof expectedZero === "number" && typeof f32ZeroV8 === "number"
        ? f32Zero === expectedZero && f32Zero === f32ZeroV8
        : false;
    write(f32, 1, 16777217);
    const f32Rounded = numberAt(f32, 1);
    write(f32, 2, -0);
    const f32NegZero = read(f32, 2);
    const f32KeepsNegZero = typeof f32NegZero === "number" && 1 / f32NegZero === -Infinity;
    const wroteF32Neg = write(f32, -1, 5);
    const f32NegAfter = isUndefined(f32, -1);
    const f32LengthAfter = numberAt(f32, "length");
    const f32ZeroUnchanged = numberAt(f32, 0);
    const i32Initial = [
      numberAt(i32, 0),
      numberAt(i32, 1),
      numberAt(i32, 2),
      numberAt(i32, 3),
      numberAt(i32, "length"),
    ];
    const i32NegBefore = isUndefined(i32, -1);
    const i32Oob = isUndefined(i32, 99);
    write(i32, 1, -77);
    write(i32, 2, 2147483648);
    const i32After = [numberAt(i32, 1), numberAt(i32, 2)];
    const arrInitial = [numberAt(arr, 0), numberAt(arr, 1), numberAt(arr, 2)];
    const arrLength = numberAt(arr, "length");
    const arrNegBefore = isUndefined(arr, -1);
    const arrOob = isUndefined(arr, 99);
    write(arr, 1, 250);
    write(arr, -1, "neg");
    write(arr, "custom", "ok");
    const tag: unknown = read(arr, "tag");
    const arrAfter = [
      numberAt(arr, 1),
      numberAt(arr, "length"),
      read(arr, -1),
      read(arr, "custom"),
      tag,
    ];
    const v8ArrOne: unknown = Reflect.apply(readIndex, undefined, ["arr", 1]);
    const v8I32Two: unknown = Reflect.apply(readIndex, undefined, ["i32", 2]);
    return {
      f32Initial,
      f32NegBefore,
      f32Oob,
      wroteF32Zero,
      f32Zero,
      f32ZeroRoundTrips,
      f32Rounded,
      f32KeepsNegZero,
      wroteF32Neg,
      f32NegAfter,
      f32LengthAfter,
      f32ZeroUnchanged,
      i32Initial,
      i32NegBefore,
      i32Oob,
      i32After,
      arrInitial,
      arrLength,
      arrNegBefore,
      arrOob,
      arrAfter,
      v8ArrOne,
      v8I32Two,
    };
  });
  expect(out.f32Initial).toEqual([1.5, -2.25, 0, 3.125, 4]);
  expect(out.f32NegBefore).toBe(true);
  expect(out.f32Oob).toBe(true);
  expect(out.wroteF32Zero).toBe(true);
  expect(out.f32Zero).toBe(Math.fround(0.1));
  expect(out.f32ZeroRoundTrips, "reading back on V8 agrees with f32 precision").toBe(true);
  expect(out.f32Rounded).toBe(Math.fround(16777217));
  expect(out.f32KeepsNegZero).toBe(true);
  expect(out.wroteF32Neg).toBe(true);
  expect(out.f32NegAfter, "Float32Array ignores negative canonical numeric indices").toBe(true);
  expect(out.f32LengthAfter).toBe(4);
  expect(out.f32ZeroUnchanged).toBe(Math.fround(0.1));
  expect(out.i32Initial).toEqual([10, -20, 30, 2147483647, 4]);
  expect(out.i32NegBefore).toBe(true);
  expect(out.i32Oob).toBe(true);
  expect(out.i32After).toEqual([-77, -2147483648]);
  expect(out.arrInitial).toEqual([100, 200, 300]);
  expect(out.arrLength).toBe(3);
  expect(out.arrNegBefore).toBe(true);
  expect(out.arrOob).toBe(true);
  expect(out.arrAfter).toEqual([250, 3, "neg", "ok", "v8-array"]);
  expect(out.v8ArrOne).toBe(250);
  expect(out.v8I32Two).toBe(-2147483648);
});

function expectedSum(level: number): number {
  let sum = 0;
  for (let i = 0; i < 150000; i++) {
    sum = (sum + ((i * 7 + level) & 0xffff)) & 0x7fffffff;
  }
  return sum;
}

test("re-entrant callbacks stay exact and chaperoned while Boa memory grows", async ({
  page,
}) => {
  await setContent(page, V8_HELPERS, { waitUntil: "domcontentloaded" });
  const before = await bridgeStats(page);
  expect(before.ctxUnchaperoned, "baseline is clean").toBe(0);
  const out = await page.evaluate(() => {
    const isObject = (v: unknown): v is object => typeof v === "object" && v !== null;
    const fieldOf = (o: unknown, key: string): unknown =>
      isObject(o) ? Reflect.get(o, key) : undefined;
    const state: unknown = Reflect.get(globalThis, "__v8State");
    const levelFn: unknown = Reflect.get(globalThis, "__v8Level");
    if (!isObject(state)) throw new Error("missing V8 state");
    if (typeof levelFn !== "function") throw new Error("missing V8 level helper");
    const callLevel: Function = levelFn;
    const boaState: Record<string, unknown> = { visits: 0, boaVisits: 0, lastV8: "none" };
    const log: { level: number; sum: number; intact: boolean }[] = [];
    function boaStep(level: number, v8State: unknown, sharedBoaState: unknown): unknown {
      const chunk = "kitesurf-bridge-".repeat(30000);
      const arr = new Array(150000);
      let sum = 0;
      for (let i = 0; i < arr.length; i++) {
        const v = (i * 7 + level) & 0xffff;
        arr[i] = v;
        sum = (sum + v) & 0x7fffffff;
      }
      let hash = 0;
      for (let i = 0; i < chunk.length; i += 997) {
        hash = (hash * 31 + chunk.charCodeAt(i)) & 0x7fffffff;
      }
      const v8Calls: unknown = fieldOf(v8State, "calls");
      const seen = typeof v8Calls === "number" ? v8Calls : 0;
      const prevBoaCalls: unknown = fieldOf(v8State, "boaCalls");
      const nextBoaCalls = (typeof prevBoaCalls === "number" ? prevBoaCalls : 0) + 1;
      if (isObject(v8State)) Reflect.set(v8State, "boaCalls", nextBoaCalls);
      const nested: unknown = fieldOf(v8State, "nested");
      if (isObject(nested)) Reflect.set(nested, "mark", "boa-" + level);
      const ownVisits: unknown = fieldOf(sharedBoaState, "boaVisits");
      const nextVisits = typeof ownVisits === "number" ? ownVisits + 1 : 0;
      if (isObject(sharedBoaState)) Reflect.set(sharedBoaState, "boaVisits", nextVisits);
      let next: unknown = null;
      if (level > 0) {
        next = Reflect.apply(callLevel, undefined, [
          level - 1,
          v8State,
          sharedBoaState,
          boaStep,
        ]);
      }
      let afterHash = 0;
      for (let i = 0; i < chunk.length; i += 997) {
        afterHash = (afterHash * 31 + chunk.charCodeAt(i)) & 0x7fffffff;
      }
      const intact =
        chunk.length === 480000 &&
        arr.length === 150000 &&
        afterHash === hash &&
        arr[0] === (level & 0xffff) &&
        arr[74999] === ((74999 * 7 + level) & 0xffff) &&
        arr[149999] === ((149999 * 7 + level) & 0xffff);
      log.push({ level: level, sum: sum, intact: intact });
      return {
        seen: seen,
        label: "boa-" + level,
        sum: sum,
        intact: intact,
        next: next,
      };
    }
    const root: unknown = Reflect.apply(callLevel, undefined, [6, state, boaState, boaStep]);
    const levels: number[] = [];
    const dones: boolean[] = [];
    const seens: number[] = [];
    let cursor: unknown = root;
    for (let i = 0; i < 20 && isObject(cursor); i++) {
      const level: unknown = Reflect.get(cursor, "level");
      const done: unknown = Reflect.get(cursor, "done");
      const seen: unknown = Reflect.get(cursor, "seen");
      if (typeof level === "number") levels.push(level);
      if (typeof done === "boolean") dones.push(done);
      if (typeof seen === "number") seens.push(seen);
      cursor = Reflect.get(cursor, "child");
    }
    const stateNested: unknown = fieldOf(state, "nested");
    return {
      rootTrace: fieldOf(root, "trace"),
      levels,
      dones,
      seens,
      log,
      stateCalls: fieldOf(state, "calls"),
      stateBoaCalls: fieldOf(state, "boaCalls"),
      stateMark: fieldOf(stateNested, "mark"),
      boaVisits: fieldOf(boaState, "visits"),
      boaBoaVisits: fieldOf(boaState, "boaVisits"),
      lastV8: fieldOf(boaState, "lastV8"),
    };
  });
  expect(out.rootTrace).toBe("V6V5V4V3V2V1V0>boa-0>boa-1>boa-2>boa-3>boa-4>boa-5>boa-6");
  expect(out.levels).toEqual([6, 5, 4, 3, 2, 1, 0]);
  expect(out.dones).toEqual([false, false, false, false, false, false, true]);
  expect(out.seens).toEqual([1, 2, 3, 4, 5, 6, 7]);
  expect(out.log.map((entry) => entry.level)).toEqual([0, 1, 2, 3, 4, 5, 6]);
  expect(out.log.every((entry) => entry.intact), "locals survive linear memory growth").toBe(
    true,
  );
  expect(out.log.map((entry) => entry.sum)).toEqual([0, 1, 2, 3, 4, 5, 6].map(expectedSum));
  expect(out.stateCalls).toBe(7);
  expect(out.stateBoaCalls).toBe(7);
  expect(out.stateMark).toBe("boa-0");
  expect(out.boaVisits).toBe(7);
  expect(out.boaBoaVisits).toBe(7);
  expect(out.lastV8).toBe("v8-0");
  const after = await bridgeStats(page);
  expect(after.ctxUnchaperoned, "every nested re-entry stayed chaperoned").toBe(0);
  expect(after.ctxReentryDepth, "no borrow remains live").toBe(0);
  expect(after.ctxReentryMax, "the callbacks nested across the bridge").toBeGreaterThan(4);
  expect(after.wasmBytes, "Boa allocations grew Wasm linear memory").toBeGreaterThan(
    before.wasmBytes,
  );
}, 120_000);
