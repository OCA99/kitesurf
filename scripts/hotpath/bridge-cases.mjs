// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";

// Match page-script's production `ksInternals` hooks so bridge cases time the real crossing path
// rather than the bare-harness fallback. Installed once when the first bridge case sets up.
function ensureBridgeInternals() {
  const sym = Symbol.for("kitesurf.internals");
  let rec = globalThis[sym];
  if (!rec || typeof rec !== "object") {
    rec = Object.create(null);
    Object.defineProperty(globalThis, sym, { value: rec });
  }
  if (!rec.wrapBoaFunction) {
    rec.wrapBoaFunction = function (call, ctor, handle) {
      if (typeof call?.c0 === "function") {
        const c0 = call.c0;
        const c1 = call.c1;
        const c2 = call.c2;
        const c3 = call.c3;
        return function () {
          if (new.target !== undefined) {
            return ctor(handle, Array.prototype.slice.call(arguments));
          }
          switch (arguments.length) {
            case 0:
              return c0(handle, this);
            case 1:
              return c1(handle, this, arguments[0]);
            case 2:
              return c2(handle, this, arguments[0], arguments[1]);
            case 3:
              return c3(handle, this, arguments[0], arguments[1], arguments[2]);
            default:
              return call(handle, this, Array.prototype.slice.call(arguments));
          }
        };
      }
      return function () {
        if (new.target !== undefined) {
          return ctor(handle, Array.prototype.slice.call(arguments));
        }
        return call(handle, this, Array.prototype.slice.call(arguments));
      };
    };
  }
  if (!rec.wrapBoaMethod) {
    rec.wrapBoaMethod = function (call, fnHandle, recvHandle) {
      if (typeof call?.m0 === "function") {
        const m0 = call.m0;
        const m1 = call.m1;
        const m2 = call.m2;
        const m3 = call.m3;
        return function () {
          switch (arguments.length) {
            case 0:
              return m0(fnHandle, recvHandle, this);
            case 1:
              return m1(fnHandle, recvHandle, this, arguments[0]);
            case 2:
              return m2(fnHandle, recvHandle, this, arguments[0], arguments[1]);
            case 3:
              return m3(fnHandle, recvHandle, this, arguments[0], arguments[1], arguments[2]);
            default:
              return call(fnHandle, recvHandle, Array.prototype.slice.call(arguments), this);
          }
        };
      }
      return function () {
        return call(fnHandle, recvHandle, Array.prototype.slice.call(arguments), this);
      };
    };
  }
  if (!rec.bridgeHelper) {
    const directCall = Function.prototype.call.bind(Function.prototype.call);
    const wmProtoGet = Function.prototype.call.bind(WeakMap.prototype.get);
    const wmProtoSet = Function.prototype.call.bind(WeakMap.prototype.set);
    rec.bridgeHelper = Object.freeze({
      kind(v) {
        if (v === undefined) return 0;
        if (v === null) return 1;
        switch (typeof v) {
          case "boolean":
            return v ? 3 : 2;
          case "number":
            return 4;
          case "string":
            return 5;
          case "function":
            return 6;
          case "object":
            return 7;
          case "symbol":
            return 8;
          default:
            return 9;
        }
      },
      num(v) {
        return v;
      },
      call0(fn, thisArg) {
        return directCall(fn, thisArg);
      },
      call1(fn, thisArg, a0) {
        return directCall(fn, thisArg, a0);
      },
      call2(fn, thisArg, a0, a1) {
        return directCall(fn, thisArg, a0, a1);
      },
      call3(fn, thisArg, a0, a1, a2) {
        return directCall(fn, thisArg, a0, a1, a2);
      },
      wmGet(map, key) {
        const v = wmProtoGet(map, key);
        return v === undefined ? -1 : v;
      },
      wmSet(map, key, val) {
        wmProtoSet(map, key, val);
      },
    });
  }
}

function makeV8PropsTarget() {
  return { x: 1, y: 2, tag: "item", flag: true, child: { z: 3 } };
}

function runBoaToV8Props(obj) {
  let sum = 0;
  for (let i = 0; i < 1000; i++) {
    const x = obj.x;
    const z = obj.child.z;
    const tagLen = obj.tag.length;
    const bonus = obj.flag ? 1 : 0;
    obj.x = (x + 3) & 0xffff;
    obj.child.z = (z + (i & 7)) & 0xffff;
    sum = (sum + x + z + tagLen + bonus) | 0;
  }
  return sum;
}

function makeV8CallHost() {
  return {
    acc: 1,
    step() {
      this.acc = (this.acc + 1) & 0xffff;
      return this.acc;
    },
    inc(n) {
      return (this.acc + n) | 0;
    },
    mix(a, b) {
      return (Math.imul(a, 7) + b) | 0;
    },
    combine(a, b, label) {
      return (a + b + label.length) | 0;
    },
  };
}

function runBoaToV8Calls(host) {
  let sum = 0;
  for (let i = 0; i < 500; i++) {
    const a = host.step();
    const b = host.inc(i);
    const c = host.mix(a, b);
    const d = host.combine(c, i, "lbl");
    sum = (sum + d) | 0;
  }
  return sum;
}

function makeBoaPropsTargetSource() {
  return `"use strict"; ({ a: 1, b: 2, label: "node", active: true, nested: { v: 7 } })`;
}

function runV8ToBoaProps(boaObj) {
  let sum = 0;
  for (let i = 0; i < 1000; i++) {
    const a = boaObj.a;
    const v = boaObj.nested.v;
    const len = boaObj.label.length;
    const flag = boaObj.active ? 1 : 0;
    boaObj.a = (a + 3) & 0xffff;
    sum = (sum + a + v + len + flag) | 0;
  }
  return sum;
}

const BOA_CALL_TARGETS_SOURCE = `"use strict"; (() => {
  const state = {
    n: 1,
    acc: 0,
    add(x) {
      this.acc = (this.acc + x) & 0xffff;
      return this.acc;
    },
  };
  return {
    reset() {
      state.n = 1;
      state.acc = 0;
    },
    fn0() {
      state.n = (state.n + 1) & 0xffff;
      return state.n;
    },
    fn1(x) {
      return (x * 3 + 1) | 0;
    },
    fn2(a, b) {
      return (a + b * 2) | 0;
    },
    fn3(a, b, s) {
      return (a + b + s.length) | 0;
    },
    state,
  };
})()`;

function runV8ToBoaCalls(targets) {
  const { fn0, fn1, fn2, fn3, state } = targets;
  let sum = 0;
  for (let i = 0; i < 400; i++) {
    const a = fn0();
    const b = fn1(i);
    const c = fn2(a, b);
    const d = fn3(c, i, "key");
    const e = state.add(i & 15);
    sum = (sum + d + e) | 0;
  }
  return sum;
}

function makePingPongHost() {
  return {
    scale: 3,
    emit(evt, cb) {
      const id = evt.id;
      const len = evt.kind.length;
      const out = cb(evt, this.scale);
      return (out + id + len) | 0;
    },
  };
}

function makeV8EnumTarget() {
  return {
    world: 1,
    view: 2,
    projection: 3,
    lightPos: 4,
    eyePos: 5,
    diffuse: 6,
    specular: 7,
    shininess: 8,
  };
}

function runBoaToV8Enum(uniforms) {
  let sum = 0;
  for (let i = 0; i < 200; i++) {
    for (const k in uniforms) {
      sum = (sum + uniforms[k] + k.length) | 0;
    }
    const keys = Object.keys(uniforms);
    sum = (sum + keys.length) | 0;
    if ((i & 7) === 0) {
      const d = Object.getOwnPropertyDescriptor(uniforms, "diffuse");
      sum = (sum + (d && d.enumerable ? d.value : 0)) | 0;
    }
  }
  return sum;
}

function makeV8IndexTarget() {
  const f32 = new Float32Array(16);
  const arr = new Array(16);
  for (let i = 0; i < 16; i++) {
    f32[i] = i + 0.5;
    arr[i] = i * 3 + 1;
  }
  return { f32, arr };
}

function runBoaToV8Index(target) {
  const { f32, arr } = target;
  let sum = 0;
  for (let i = 0; i < 250; i++) {
    let acc = 0;
    for (let j = 0; j < 16; j++) {
      const v = f32[j];
      const a = arr[j];
      f32[j] = v + 0.25;
      acc += v + a;
    }
    sum = (sum + (acc | 0)) | 0;
  }
  return sum;
}

function runPingPong(host) {
  let sum = 0;
  const evt = { id: 0, kind: "tick" };
  const cb = (e, scale) => {
    const same = e === evt ? 1 : 0;
    return (Math.imul(e.id, scale) + same) | 0;
  };
  for (let i = 0; i < 500; i++) {
    evt.id = i;
    sum = (sum + host.emit(evt, cb)) | 0;
  }
  return sum;
}

const BOA_HARNESS_SOURCE = `"use strict"; (() => {
  const boaToV8Props = ${runBoaToV8Props};
  const boaToV8Calls = ${runBoaToV8Calls};
  const boaToV8Enum = ${runBoaToV8Enum};
  const boaToV8Index = ${runBoaToV8Index};
  const pingPong = ${runPingPong};
  return {
    boaToV8Props,
    boaToV8Calls,
    boaToV8Enum,
    boaToV8Index,
    pingPong,
  };
})()`;

/** Registers high-frequency V8 <-> Boa crossing benchmarks (thousands of crossings per call).
 * @returns {void} */
export function registerBridgeCases({ run, check }) {
  const expectedBoaToV8Props = runBoaToV8Props(makeV8PropsTarget());
  run(
    "js.bridge-boa-to-v8-props",
    (state) => {
      state.target.x = 1;
      state.target.child.z = 3;
      state.result = state.harness.boaToV8Props(state.target);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_HARNESS_SOURCE),
          target: makeV8PropsTarget(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedBoaToV8Props,
          `js.bridge-boa-to-v8-props: ${result} !== ${expectedBoaToV8Props}`,
        ),
      batch: 4,
    },
  );

  const expectedBoaToV8Calls = runBoaToV8Calls(makeV8CallHost());
  run(
    "js.bridge-boa-to-v8-calls",
    (state) => {
      state.host.acc = 1;
      state.result = state.harness.boaToV8Calls(state.host);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_HARNESS_SOURCE),
          host: makeV8CallHost(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedBoaToV8Calls,
          `js.bridge-boa-to-v8-calls: ${result} !== ${expectedBoaToV8Calls}`,
        ),
      batch: 4,
    },
  );

  const expectedV8ToBoaProps = runV8ToBoaProps({
    a: 1,
    b: 2,
    label: "node",
    active: true,
    nested: { v: 7 },
  });
  run(
    "js.bridge-v8-to-boa-props",
    (state) => {
      state.boaObj.a = 1;
      state.result = runV8ToBoaProps(state.boaObj);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          boaObj: core.ks_eval_page(makeBoaPropsTargetSource()),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedV8ToBoaProps,
          `js.bridge-v8-to-boa-props: ${result} !== ${expectedV8ToBoaProps}`,
        ),
      batch: 4,
    },
  );

  const expectedV8ToBoaCalls = (() => {
    let n = 1;
    const targets = {
      fn0() {
        n = (n + 1) & 0xffff;
        return n;
      },
      fn1(x) {
        return (x * 3 + 1) | 0;
      },
      fn2(a, b) {
        return (a + b * 2) | 0;
      },
      fn3(a, b, s) {
        return (a + b + s.length) | 0;
      },
      state: {
        acc: 0,
        add(x) {
          this.acc = (this.acc + x) & 0xffff;
          return this.acc;
        },
      },
    };
    return runV8ToBoaCalls(targets);
  })();
  run(
    "js.bridge-v8-to-boa-calls",
    (state) => {
      state.targets.reset();
      state.result = runV8ToBoaCalls(state.targets);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          targets: core.ks_eval_page(BOA_CALL_TARGETS_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedV8ToBoaCalls,
          `js.bridge-v8-to-boa-calls: ${result} !== ${expectedV8ToBoaCalls}`,
        ),
      batch: 4,
    },
  );

  const expectedBoaToV8Enum = runBoaToV8Enum(makeV8EnumTarget());
  run(
    "js.bridge-boa-to-v8-enum",
    (state) => {
      state.result = state.harness.boaToV8Enum(state.uniforms);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_HARNESS_SOURCE),
          uniforms: makeV8EnumTarget(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedBoaToV8Enum,
          `js.bridge-boa-to-v8-enum: ${result} !== ${expectedBoaToV8Enum}`,
        ),
      batch: 4,
    },
  );

  const expectedBoaToV8Index = runBoaToV8Index(makeV8IndexTarget());
  run(
    "js.bridge-boa-to-v8-index",
    (state) => {
      for (let i = 0; i < 16; i++) state.target.f32[i] = i + 0.5;
      state.result = state.harness.boaToV8Index(state.target);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_HARNESS_SOURCE),
          target: makeV8IndexTarget(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedBoaToV8Index,
          `js.bridge-boa-to-v8-index: ${result} !== ${expectedBoaToV8Index}`,
        ),
      batch: 4,
    },
  );

  const expectedPingPong = runPingPong(makePingPongHost());
  run(
    "js.bridge-pingpong",
    (state) => {
      state.result = state.harness.pingPong(state.host);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_HARNESS_SOURCE),
          host: makePingPongHost(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(result === expectedPingPong, `js.bridge-pingpong: ${result} !== ${expectedPingPong}`),
      batch: 4,
    },
  );
}
