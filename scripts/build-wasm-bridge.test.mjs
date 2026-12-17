// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const GLUE = "export function import1(a,b,c,d){globalThis.__ks_state.fetchResource(a,b,c,d)}";

function loadBridgePreamble() {
  const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  const marker = "const preamble = `// BRIDGE-TRAMP-MARKER-v1";
  const start = source.indexOf(marker) + "const preamble = `".length;
  const end = source.indexOf("`;", start);
  assert.ok(start > 0 && end > start, "BRIDGE-TRAMP preamble found");
  const preamble = source.slice(start, end);
  const names = [
    "__ks_bridge_maps",
    "__ksV8Mirror",
    "__ks_v8_mirror_set",
    "__ks_v8_mirror_del",
    "__ks_v8_mirror_clear",
    "__ks_v8_key_set",
    "__ksBoaKeys",
    "__ksPackHostRet",
    "__ks_host_ret_tag",
    "__ks_host_ret_handle",
    "__ks_host_take_val",
    "__ks_host_clear_val",
    "__ks_v8_get_id",
    "__ks_v8_get_idx",
    "__ks_v8_set_idx",
    "__ks_v8_set_id",
    "__ks_v8_set_idx_val",
    "__ks_v8_set_id_val",
    "__ks_v8_call0",
    "__ks_v8_call1",
    "__ks_v8_call2",
    "__ks_v8_call3",
    "__ksTargetHandles",
    "__ksOurV8",
    "__ksV8BoaCache",
    "__ksV8FnHandles",
  ];
  return new Function(`${preamble}\nreturn { ${names.join(", ")} };`)();
}

test("the bridge maps expose four shared WeakMaps", () => {
  const env = loadBridgePreamble();
  const maps = env.__ks_bridge_maps();
  assert.equal(maps.length, 4);
  for (const m of maps) assert.ok(m instanceof WeakMap);
  assert.equal(new Set(maps).size, 4);
  assert.deepEqual(maps, [
    env.__ksTargetHandles,
    env.__ksOurV8,
    env.__ksV8BoaCache,
    env.__ksV8FnHandles,
  ]);
  const key = {};
  env.__ksV8BoaCache.set(key, 17);
  assert.equal(env.__ksV8BoaCache.get(key), 17);
});

test("the v8 mirror sets, deletes and clears handles", () => {
  const env = loadBridgePreamble();
  const a = {};
  const b = {};
  env.__ks_v8_mirror_set(3, a);
  env.__ks_v8_mirror_set(7, b);
  assert.equal(env.__ksV8Mirror[3], a);
  assert.equal(env.__ksV8Mirror[7], b);
  env.__ks_v8_mirror_del(3);
  assert.equal(env.__ksV8Mirror[3], undefined);
  assert.equal(env.__ksV8Mirror[7], b);
  env.__ks_v8_mirror_clear();
  assert.equal(env.__ksV8Mirror.length, 0);
  assert.equal(env.__ksV8Mirror[7], undefined);
  let intercepted = false;
  Object.defineProperty(Array.prototype, "9", {
    configurable: true,
    set() {
      intercepted = true;
    },
  });
  try {
    env.__ks_v8_mirror_set(9, a);
    env.__ks_v8_key_set(9, "k");
  } finally {
    delete Array.prototype[9];
  }
  assert.equal(intercepted, false);
  assert.equal(env.__ksV8Mirror[9], a);
  assert.equal(env.__ksBoaKeys[9], "k");
});

test("host return channel packs scalars, cached handles and values", () => {
  const env = loadBridgePreamble();
  const target = {
    num: 4.5,
    inf: Infinity,
    negZero: -0,
    nan: NaN,
    bool: true,
    no: false,
    nil: null,
    undef: undefined,
    str: "hello",
    sym: Symbol.for("ks.host"),
    big: 7n,
  };
  env.__ks_v8_mirror_set(0, target);
  for (const [id, key] of [
    [1, "num"],
    [2, "inf"],
    [3, "negZero"],
    [4, "nan"],
    [5, "bool"],
    [6, "no"],
    [7, "nil"],
    [8, "undef"],
    [9, "str"],
    [10, "sym"],
    [11, "big"],
  ]) {
    env.__ks_v8_key_set(id, key);
  }

  // Numbers cross directly without packing a new host return.
  env.__ksPackHostRet("sentinel");
  assert.equal(env.__ks_host_ret_tag(), 5);
  assert.equal(env.__ks_v8_get_id(0, 1), 4.5);
  assert.equal(env.__ks_v8_get_id(0, 2), Infinity);
  assert.equal(Object.is(env.__ks_v8_get_id(0, 3), -0), true);
  assert.equal(env.__ks_host_ret_tag(), 5);
  assert.equal(env.__ks_host_take_val(), undefined);

  const scalar = (id, key, tag, value) => {
    const r = env.__ks_v8_get_id(0, id);
    assert.ok(Number.isNaN(r), key);
    assert.equal(env.__ks_host_ret_tag(), tag, key);
    assert.equal(env.__ks_host_ret_handle(), 0, key);
    assert.equal(env.__ks_host_take_val(), value, key);
    assert.equal(env.__ks_host_take_val(), undefined, key);
  };
  scalar(4, "nan", 4, undefined);
  scalar(5, "bool", 3, undefined);
  scalar(6, "no", 2, undefined);
  scalar(7, "nil", 1, undefined);
  scalar(8, "undef", 0, undefined);
  scalar(9, "str", 5, "hello");
  scalar(10, "sym", 8, Symbol.for("ks.host"));
  scalar(11, "big", 9, 7n);

  const obj = { cached: true };
  env.__ks_v8_mirror_set(1, { obj });
  assert.equal(env.__ks_v8_key_set(12, "obj"), undefined);
  env.__ksV8BoaCache.set(obj, 42);
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 12)));
  assert.equal(env.__ks_host_ret_tag(), 10);
  assert.equal(env.__ks_host_ret_handle(), 42);
  assert.equal(env.__ks_host_take_val(), obj);
  assert.equal(env.__ks_host_take_val(), undefined);
  // A cached-handle hit keeps the value for the stale-handle fallback; the next fused op drops it.
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 12)));
  assert.equal(env.__ks_host_ret_tag(), 10);
  env.__ks_v8_get_id(0, 1);
  assert.equal(env.__ks_host_take_val(), undefined);

  const ours = {};
  env.__ksV8BoaCache.delete(obj);
  env.__ksOurV8.set(ours, 9);
  env.__ks_v8_mirror_set(2, { ours });
  env.__ks_v8_key_set(13, "ours");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(2, 13)));
  assert.equal(env.__ks_host_ret_tag(), 11);
  assert.equal(env.__ks_host_ret_handle(), 9);
  assert.equal(env.__ks_host_take_val(), undefined);

  const fn = () => 1;
  env.__ksV8FnHandles.set(fn, 11);
  env.__ks_v8_mirror_set(3, { fn });
  env.__ks_v8_key_set(14, "fn");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(3, 14)));
  assert.equal(env.__ks_host_ret_tag(), 12);
  assert.equal(env.__ks_host_ret_handle(), 11);
  assert.equal(env.__ks_host_take_val(), fn);
  assert.equal(env.__ks_host_take_val(), undefined);

  const fresh = () => 2;
  env.__ks_v8_mirror_set(4, { fresh });
  env.__ks_v8_key_set(15, "fresh");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(4, 15)));
  assert.equal(env.__ks_host_ret_tag(), 6);
  assert.equal(env.__ks_host_take_val(), fresh);
});

test("fused get/set cross keys, indices and mirror slots", () => {
  const env = loadBridgePreamble();
  const arr = [10, 20, 30];
  arr.label = "arr";
  const f32 = new Float32Array([1.5, -2.25]);
  env.__ks_v8_mirror_set(0, arr);
  env.__ks_v8_mirror_set(1, f32);
  env.__ks_v8_key_set(1, "label");

  assert.equal(env.__ks_v8_get_idx(0, 0), 10);
  assert.equal(env.__ks_v8_get_idx(0, 2), 30);
  const label = env.__ks_v8_get_id(0, 1);
  assert.ok(Number.isNaN(label));
  assert.equal(env.__ks_host_ret_tag(), 5);
  assert.equal(env.__ks_host_take_val(), "arr");
  assert.equal(env.__ks_v8_get_idx(1, 1), -2.25);
  const missing = env.__ks_v8_get_idx(0, 9);
  assert.ok(Number.isNaN(missing));
  assert.equal(env.__ks_host_ret_tag(), 0);

  assert.equal(env.__ks_v8_set_idx(0, 1, 4, 250), true);
  assert.equal(arr[1], 250);
  assert.equal(env.__ks_v8_set_id(0, 1, 4, 9), true);
  assert.equal(arr.label, 9);
  env.__ks_v8_key_set(2, "u");
  assert.equal(env.__ks_v8_set_id(0, 2, 0, 0), true);
  assert.equal(arr.u, undefined);
  assert.equal(env.__ks_v8_set_id(0, 2, 1, 0), true);
  assert.equal(arr.u, null);
  assert.equal(env.__ks_v8_set_id(0, 2, 2, 0), true);
  assert.equal(arr.u, false);
  assert.equal(env.__ks_v8_set_id(0, 2, 3, 0), true);
  assert.equal(arr.u, true);

  const val = { byRef: 1 };
  env.__ks_v8_mirror_set(5, val);
  assert.equal(env.__ks_v8_set_id(0, 2, 13, 5), true);
  assert.equal(arr.u, val);
  assert.equal(env.__ks_v8_set_idx_val(0, 2, "str"), true);
  assert.equal(arr[2], "str");
  env.__ks_v8_key_set(3, "obj");
  assert.equal(env.__ks_v8_set_id_val(0, 3, val), true);
  assert.equal(arr.obj, val);

  // A setter runs after the mirror value is read, so later mirror edits cannot change it.
  let seen;
  let slot = 6;
  const holder = {
    set x(v) {
      seen = v;
      env.__ks_v8_mirror_del(6);
      env.__ks_v8_mirror_set(7, { replaced: true });
    },
  };
  const original = { original: true };
  env.__ks_v8_mirror_set(slot, holder);
  env.__ks_v8_mirror_set(7, original);
  env.__ks_v8_key_set(4, "x");
  assert.equal(env.__ks_v8_set_id(slot, 4, 13, 7), true);
  assert.equal(seen, original);
});

test("fused 0..3-arg calls pass this and arguments by tag", () => {
  const env = loadBridgePreamble();
  const calls = [];
  function fn(...args) {
    calls.push({ self: this, args });
    return args.reduce((a, b) => a + b, 100);
  }
  const receiver = { mark: "recv" };
  env.__ks_v8_mirror_set(0, fn);
  env.__ks_v8_mirror_set(1, receiver);
  env.__ks_v8_mirror_set(2, "mirror-arg");

  assert.equal(env.__ks_v8_call0(0, 0, 0, undefined), 100);
  assert.equal(calls.at(-1).self, undefined);
  assert.deepEqual(calls.at(-1).args, []);

  // this tag 13 reads mirror slot 1; arg tag 4 is the number 2.5.
  assert.equal(env.__ks_v8_call1(0, 13 | (4 << 4), 1, undefined, 2.5, undefined), 102.5);
  assert.equal(calls.at(-1).self, receiver);
  assert.deepEqual(calls.at(-1).args, [2.5]);

  // Arg 0 tag 13 reads mirror slot 2; arg 1 tag 14 passes the externref argument.
  env.__ks_v8_call2(0, 0 | (13 << 4) | (14 << 8), 0, undefined, 2, undefined, 0, "direct");
  assert.deepEqual(calls.at(-1).args, ["mirror-arg", "direct"]);

  calls.length = 0;
  const echo = (a, b) => [a, b];
  env.__ks_v8_mirror_set(3, echo);
  env.__ks_v8_mirror_set(4, "from-mirror");
  env.__ks_v8_call2(3, 0 | (13 << 4) | (14 << 8), 0, undefined, 4, undefined, 0, "from-val");
  // Result is an array object -> tag 7 with the array in the host channel.
  assert.equal(env.__ks_host_ret_tag(), 7);
  const pair = env.__ks_host_take_val();
  assert.deepEqual(pair, ["from-mirror", "from-val"]);

  const sum3 = (a, b, c) => a + b + c;
  env.__ks_v8_mirror_set(5, sum3);
  const tags = 4 | (4 << 4) | (4 << 8) | (4 << 12);
  assert.equal(env.__ks_v8_call3(5, tags, 1, undefined, 1, undefined, 2, undefined, 3, undefined), 6);

  // Non-number returns pack into the host channel; strings use tag 5.
  const greet = function () {
    return "hi:" + (this && this.mark);
  };
  env.__ks_v8_mirror_set(6, greet);
  const r = env.__ks_v8_call0(6, 13, 1, undefined);
  assert.ok(Number.isNaN(r));
  assert.equal(env.__ks_host_ret_tag(), 5);
  assert.equal(env.__ks_host_take_val(), "hi:recv");
});

test("fused bridge helpers stay re-entrant and ignore page patching", () => {
  const env = loadBridgePreamble();
  const inner = { kind: "inner" };
  const outer = { kind: "outer" };
  const state = {
    get outer() {
      const r = env.__ks_v8_get_id(1, 2);
      assert.ok(Number.isNaN(r));
      assert.equal(env.__ks_host_ret_tag(), 7);
      assert.equal(env.__ks_host_take_val(), inner);
      env.__ks_v8_mirror_set(0, { outer: "mutated" });
      return outer;
    },
  };
  env.__ks_v8_mirror_set(0, state);
  env.__ks_v8_mirror_set(1, { inner });
  env.__ks_v8_key_set(1, "outer");
  env.__ks_v8_key_set(2, "inner");
  const outerResult = env.__ks_v8_get_id(0, 1);
  assert.ok(Number.isNaN(outerResult));
  assert.equal(env.__ks_host_ret_tag(), 7);
  assert.equal(env.__ks_host_take_val(), outer);

  const savedCall = Function.prototype.call;
  const savedGet = Reflect.get;
  const savedSet = Reflect.set;
  const savedWmGet = WeakMap.prototype.get;
  const fn = function (x) {
    return x + 1;
  };
  const target = { n: 4 };
  const cached = { cached: 1 };
  env.__ks_v8_mirror_set(2, fn);
  env.__ks_v8_mirror_set(3, target);
  env.__ks_v8_mirror_set(4, { cached });
  env.__ks_v8_key_set(3, "n");
  env.__ks_v8_key_set(4, "m");
  env.__ks_v8_key_set(5, "cached");
  env.__ksV8BoaCache.set(cached, 21);
  let got;
  let called;
  let setOk;
  let tag;
  let handle;
  let val;
  try {
    Function.prototype.call = () => {
      throw new Error("patched call");
    };
    Reflect.get = () => {
      throw new Error("patched get");
    };
    Reflect.set = () => {
      throw new Error("patched set");
    };
    WeakMap.prototype.get = () => {
      throw new Error("patched wmGet");
    };
    got = env.__ks_v8_get_id(3, 3);
    called = env.__ks_v8_call1(2, 0 | (4 << 4), 0, undefined, 9, undefined);
    setOk = env.__ks_v8_set_id(3, 4, 4, 7);
    env.__ks_v8_get_id(4, 5);
    tag = env.__ks_host_ret_tag();
    handle = env.__ks_host_ret_handle();
    val = env.__ks_host_take_val();
  } finally {
    Function.prototype.call = savedCall;
    Reflect.get = savedGet;
    Reflect.set = savedSet;
    WeakMap.prototype.get = savedWmGet;
  }
  assert.equal(got, 4);
  assert.equal(called, 10);
  assert.equal(setOk, true);
  assert.equal(target.m, 7);
  assert.equal(tag, 10);
  assert.equal(handle, 21);
  assert.equal(val, cached);
});

test("the generated import calls the private bridge directly", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "build-wasm-bridge-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, "kitesurf_core.js"), GLUE);
  writeFileSync(join(dir, "kitesurf_core.d.ts"), "");
  const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  const at = source.indexOf("{", source.indexOf("hide fetchResource bridge"));
  const block = source.slice(at, source.indexOf("// Every trap"));
  new Function("resolve", "PKG_DIR", "readFileSync", "writeFileSync", block)(
    (...p) => p.join("/"),
    dir,
    readFileSync,
    writeFileSync,
  );
  const glue = await import(pathToFileURL(join(dir, "kitesurf_core.js")).href);
  const seen = [];
  const bridge = () => {};
  const nativeCall = Function.prototype.call;
  t.after(() => (Function.prototype.call = nativeCall));
  glue.__setBridgeFetchResource(bridge);
  Function.prototype.call = function (...args) {
    if (this === bridge) seen.push(this);
    return Reflect.apply(nativeCall, this, args);
  };
  glue.import1(7, "https://a.test/x.css", "stylesheet", "cors");
  assert.deepEqual(seen, []);
});
