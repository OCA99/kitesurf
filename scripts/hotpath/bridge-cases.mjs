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
        const c4 = call.c4;
        const c5 = call.c5;
        const construct = ctor;
        return function () {
          if (new.target !== undefined) {
            if (construct.c0 && construct.c1 && construct.c2 && construct.c3) {
              switch (arguments.length) {
                case 0:
                  return construct.c0(handle);
                case 1:
                  return construct.c1(handle, arguments[0]);
                case 2:
                  return construct.c2(handle, arguments[0], arguments[1]);
                case 3:
                  return construct.c3(handle, arguments[0], arguments[1], arguments[2]);
              }
            }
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
            case 4:
              if (c4) {
                return c4(handle, this, arguments[0], arguments[1], arguments[2], arguments[3]);
              }
              break;
            case 5:
              if (c5) {
                return c5(
                  handle,
                  this,
                  arguments[0],
                  arguments[1],
                  arguments[2],
                  arguments[3],
                  arguments[4],
                );
              }
              break;
            default:
              break;
          }
          return call(handle, this, Array.prototype.slice.call(arguments));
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

// Additional coverage: strings, varargs constructions, prototype ops, typed arrays,
// V8->Boa enumeration/indexing, accessors/proxies and a mock DOM tree.
function repeatChar(ch, n) {
  let s = "";
  for (let i = 0; i < n; i++) s += ch;
  return s;
}

const STRING_LONG_SEED = repeatChar("L", 80) + "-tail";
const STRING_WIDE_SEED = "café-漢字-😀-" + repeatChar("Ω", 48);
const BOA_STRING_LONG = repeatChar("B", 80) + "-tail-終-😀";
const BOA_STRING_WIDE = "日本語-é-😀-" + repeatChar("Ж", 40);

function makeV8StringHost() {
  return {
    dynamic: "seed",
    long: STRING_LONG_SEED,
    wide: STRING_WIDE_SEED,
    echoLong(prefix, text, suffix) {
      return `${prefix}|${text}|${suffix}`;
    },
    echoWide(text, n) {
      return `Ω${text.slice(n % 7)}✓${text.length}`;
    },
  };
}

function runBoaToV8Strings(host) {
  let sum = 0;
  const pad = repeatChar("q", 64);
  for (let i = 0; i < 64; i++) {
    const dyn = "s" + i + ":" + pad;
    host.dynamic = dyn;
    const readBack = host.dynamic;
    sum = (sum + readBack.length + dyn.length) | 0;
    const longRead = host.long;
    host.long = longRead.slice(0, 8) + i + ":" + longRead.slice(8);
    sum = (sum + host.long.length + longRead.charCodeAt(i % longRead.length)) | 0;
    const wideRead = host.wide;
    sum = (sum + wideRead.length + wideRead.charCodeAt((i * 3) % wideRead.length)) | 0;
    const echoedLong = host.echoLong("L" + i, longRead, "end" + (i & 7));
    sum = (sum + echoedLong.length + echoedLong.charCodeAt(echoedLong.length - 1)) | 0;
    const echoedWide = host.echoWide(wideRead, i);
    sum = (sum + echoedWide.length + echoedWide.charCodeAt((i * 5) % echoedWide.length)) | 0;
  }
  return sum;
}

const BOA_STRING_TARGET_SOURCE = `"use strict"; (() => {
  const fill = ${repeatChar};
  return {
    long: fill("B", 80) + "-tail-終-😀",
    wide: "日本語-é-😀-" + fill("Ж", 40),
    short: "seed",
    dyn: "",
  };
})()`;

function runV8ToBoaStrings(boa) {
  let sum = 0;
  const pad = repeatChar("λ", 40);
  for (let i = 0; i < 64; i++) {
    const longRead = boa.long;
    const wideRead = boa.wide;
    const dyn = "v8-" + i + "-" + pad + "-😀";
    boa.dyn = dyn;
    const dynBack = boa.dyn;
    boa.short = "s" + i;
    const shortBack = boa.short;
    sum =
      (sum +
        longRead.length +
        longRead.charCodeAt(i % longRead.length) +
        wideRead.length +
        wideRead.charCodeAt((i * 3) % wideRead.length) +
        dynBack.length +
        dynBack.charCodeAt((i * 5) % dynBack.length) +
        shortBack.length +
        dyn.length) |
      0;
  }
  return sum;
}

function makeV8ConstructHost() {
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 3 + this.b * 7) | 0;
    }
  }
  return {
    V8Class,
    sum5(a, b, c, d, e) {
      return (a + b * 2 + c * 3 + d * 4 + e * 5) | 0;
    },
  };
}

function runBoaToV8ConstructVarargs(host) {
  const V8Class = host.V8Class;
  let sum = 0;
  for (let i = 0; i < 120; i++) {
    const inst = new V8Class(i + 1, i * 2 + 3);
    const t = inst.total();
    const s = host.sum5(i, i + 1, i + 2, i + 3, i + 4);
    sum = (sum + t + s + inst.a + inst.b) | 0;
  }
  return sum;
}

const BOA_CONSTRUCT_TARGETS_SOURCE = `"use strict"; (() => {
  class BoaClass {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 5 + this.b * 2) | 0;
    }
  }
  return {
    BoaClass: BoaClass,
    boaSum5(a, b, c, d, e) {
      return (a * 2 + b * 3 + c * 5 + d * 7 + e * 11) | 0;
    },
  };
})()`;

function makeBoaConstructTargetsRef() {
  class BoaClass {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 5 + this.b * 2) | 0;
    }
  }
  return {
    BoaClass,
    boaSum5(a, b, c, d, e) {
      return (a * 2 + b * 3 + c * 5 + d * 7 + e * 11) | 0;
    },
  };
}

function runV8ToBoaConstructVarargs(targets) {
  const BoaClass = targets.BoaClass;
  const boaSum5 = targets.boaSum5;
  let sum = 0;
  for (let i = 0; i < 120; i++) {
    const inst = new BoaClass(i + 2, i * 3 + 1);
    const t = inst.total();
    const s = boaSum5(i, i + 1, i + 2, i + 3, i + 4);
    sum = (sum + t + s + inst.a + inst.b) | 0;
  }
  return sum;
}

function makeV8ProtoFixture() {
  class V8Base {
    baseMethod(n) {
      return (this.seed + n + 1) | 0;
    }
  }
  V8Base.prototype.baseProp = 7;
  class V8Mid extends V8Base {
    constructor() {
      super();
      this.seed = 11;
      this.tmp = 1;
    }
    midMethod(n) {
      return (this.seed * 2 + n + 3) | 0;
    }
  }
  V8Mid.prototype.midProp = 13;
  const v8Inst = new V8Mid();
  const v8Obj = Object.create(V8Mid.prototype);
  v8Obj.seed = 17;
  v8Obj.tmp = 1;
  return { V8Base, V8Mid, v8Inst, v8Obj };
}

function runBoaToV8ProtoOps(host) {
  const V8Base = host.V8Base;
  const v8Inst = host.v8Inst;
  const v8Obj = host.v8Obj;
  let sum = 0;
  for (let i = 0; i < 80; i++) {
    v8Obj.tmp = i + 1;
    const inTmp = "tmp" in v8Obj;
    const inBase = "baseProp" in v8Obj;
    const inMissing = "missing" in v8Obj;
    const deleted = delete v8Obj.tmp;
    const inTmpAfter = "tmp" in v8Obj;
    const isBase = v8Inst instanceof V8Base;
    sum =
      (sum +
        (inTmp ? 1 : 0) +
        (inBase ? 2 : 0) +
        (inMissing ? 4 : 0) +
        (deleted ? 8 : 0) +
        (inTmpAfter ? 16 : 0) +
        (isBase ? 32 : 0) +
        v8Obj.baseProp +
        v8Obj.midProp +
        v8Obj.baseMethod(i) +
        v8Obj.midMethod(i)) |
      0;
  }
  return sum;
}

const BOA_PROTO_TARGETS_SOURCE = `"use strict"; (() => {
  class BoaBase {
    baseMethod(n) {
      return (this.seed + n + 2) | 0;
    }
  }
  BoaBase.prototype.baseProp = 5;
  class BoaMid extends BoaBase {
    constructor() {
      super();
      this.seed = 9;
      this.tmp = 1;
    }
    midMethod(n) {
      return (this.seed * 3 + n + 4) | 0;
    }
  }
  BoaMid.prototype.midProp = 3;
  const boaInst = new BoaMid();
  const boaObj = Object.create(BoaMid.prototype);
  boaObj.seed = 12;
  boaObj.tmp = 1;
  return { BoaBase: BoaBase, BoaMid: BoaMid, boaInst: boaInst, boaObj: boaObj };
})()`;

function makeBoaProtoTargetsRef() {
  class BoaBase {
    baseMethod(n) {
      return (this.seed + n + 2) | 0;
    }
  }
  BoaBase.prototype.baseProp = 5;
  class BoaMid extends BoaBase {
    constructor() {
      super();
      this.seed = 9;
      this.tmp = 1;
    }
    midMethod(n) {
      return (this.seed * 3 + n + 4) | 0;
    }
  }
  BoaMid.prototype.midProp = 3;
  const boaInst = new BoaMid();
  const boaObj = Object.create(BoaMid.prototype);
  boaObj.seed = 12;
  boaObj.tmp = 1;
  return { BoaBase, BoaMid, boaInst, boaObj };
}

function runV8ToBoaProtoOps(targets) {
  const BoaBase = targets.BoaBase;
  const boaInst = targets.boaInst;
  const boaObj = targets.boaObj;
  let sum = 0;
  for (let i = 0; i < 80; i++) {
    const inTmp = "tmp" in boaObj;
    const inBase = "baseProp" in boaObj;
    const inMissing = "missing" in boaObj;
    const isBase = boaInst instanceof BoaBase;
    sum =
      (sum +
        (inTmp ? 1 : 0) +
        (inBase ? 2 : 0) +
        (inMissing ? 4 : 0) +
        (isBase ? 8 : 0) +
        boaObj.baseProp +
        boaObj.midProp +
        boaObj.baseMethod(i) +
        boaObj.midMethod(i)) |
      0;
  }
  return sum;
}

function makeV8TypedArrayFixture() {
  const makeMatrix = (seed) => {
    const m = new Float32Array(16);
    for (let i = 0; i < 16; i++) m[i] = ((i * 3 + seed * 2) % 5) - 2;
    return m;
  };
  const bytes = new Uint8Array(128);
  for (let i = 0; i < 128; i++) bytes[i] = (i * 37 + 11) & 0xff;
  const host = {
    m0: makeMatrix(1),
    m1: makeMatrix(2),
    m2: makeMatrix(3),
    m3: makeMatrix(4),
    bytes,
  };
  const initial = {
    m0: new Float32Array(host.m0),
    m1: new Float32Array(host.m1),
    m2: new Float32Array(host.m2),
    m3: new Float32Array(host.m3),
    bytes: new Uint8Array(bytes),
  };
  return {
    host,
    reset() {
      host.m0.set(initial.m0);
      host.m1.set(initial.m1);
      host.m2.set(initial.m2);
      host.m3.set(initial.m3);
      host.bytes.set(initial.bytes);
    },
  };
}

function mul4(dst, a, b) {
  for (let c = 0; c < 4; c++) {
    const b0 = b[c * 4];
    const b1 = b[c * 4 + 1];
    const b2 = b[c * 4 + 2];
    const b3 = b[c * 4 + 3];
    for (let r = 0; r < 4; r++) {
      dst[c * 4 + r] = a[r] * b0 + a[4 + r] * b1 + a[8 + r] * b2 + a[12 + r] * b3;
    }
  }
}

function runBoaToV8TypedArrays(host) {
  const m0 = host.m0;
  const m1 = host.m1;
  const m2 = host.m2;
  const m3 = host.m3;
  const bytes = host.bytes;
  let sum = 0;
  for (let i = 0; i < 4; i++) {
    mul4(m2, m0, m1);
    mul4(m3, m1, m0);
    sum = (sum + m2[(i * 5) & 15] + m3[(i * 7 + 3) & 15]) | 0;
  }
  sum = (sum + m0.length + m0.byteLength + m1.length + m1.byteLength) | 0;
  sum = (sum + bytes.length + bytes.byteLength) | 0;
  const view = bytes.subarray(0, 64);
  const src = bytes.subarray(64, 80);
  view.set(src, 16);
  sum = (sum + view.length + view.byteLength + src.length + src.byteLength) | 0;
  for (let i = 0; i < 8; i++) sum = (sum + view[i * 5 + 1]) | 0;
  const half = m1.subarray(0, 8);
  m3.set(half, 4);
  sum = (sum + m3.length + half.length + m3[5]) | 0;
  return sum;
}

const BOA_ENUM_INDEX_TARGETS_SOURCE = `"use strict"; (() => {
  const uniforms = {
    world: 1,
    view: 2,
    projection: 3,
    lightPos: 4,
    eyePos: 5,
    diffuse: 6,
    specular: 7,
    shininess: 8,
  };
  const arr = new Array(16);
  const f32 = new Float32Array(16);
  function reset() {
    for (let i = 0; i < 16; i++) {
      arr[i] = i * 3 + 1;
      f32[i] = i + 0.5;
    }
  }
  reset();
  return { uniforms: uniforms, arr: arr, f32: f32, reset: reset };
})()`;

function makeBoaEnumIndexTargetsRef() {
  const uniforms = {
    world: 1,
    view: 2,
    projection: 3,
    lightPos: 4,
    eyePos: 5,
    diffuse: 6,
    specular: 7,
    shininess: 8,
  };
  const arr = new Array(16);
  const f32 = new Float32Array(16);
  function reset() {
    for (let i = 0; i < 16; i++) {
      arr[i] = i * 3 + 1;
      f32[i] = i + 0.5;
    }
  }
  reset();
  return { uniforms, arr, f32, reset };
}

function runV8ToBoaEnumIndex(targets) {
  const uniforms = targets.uniforms;
  const arr = targets.arr;
  const f32 = targets.f32;
  let sum = 0;
  for (let i = 0; i < 100; i++) {
    for (const k in uniforms) sum = (sum + uniforms[k] + k.length) | 0;
    const keys = Object.keys(uniforms);
    sum = (sum + keys.length) | 0;
    if ((i & 7) === 0) {
      const d = Object.getOwnPropertyDescriptor(uniforms, "diffuse");
      sum = (sum + (d && d.enumerable ? d.value : 0)) | 0;
    }
    let acc = 0;
    for (let j = 0; j < 16; j++) {
      const v = f32[j];
      const a = arr[j];
      f32[j] = v + 0.25;
      arr[j] = a + 1;
      acc += v + a;
    }
    sum = (sum + (acc | 0)) | 0;
  }
  return sum;
}

const V8_ACCESSOR_BASE = 5;

function makeV8AccessorHost() {
  return {
    base: V8_ACCESSOR_BASE,
    calls: 0,
    get next() {
      this.calls = (this.calls + 1) & 0xffff;
      return (this.base + this.calls) | 0;
    },
    set next(v) {
      this.base = v & 0xffff;
    },
    get label() {
      return "v" + (this.base & 7);
    },
    set label(v) {
      this.base = (this.base + v.length) & 0xffff;
    },
  };
}

function makeV8CountingProxy() {
  const state = { calls: 0 };
  const target = { alpha: 3, beta: 5, label: "px" };
  const proxy = new Proxy(target, {
    get(t, key) {
      state.calls = (state.calls + 1) & 0xffff;
      const v = t[key];
      return typeof v === "number" ? (v + (state.calls & 7)) | 0 : v;
    },
  });
  return { proxy, state };
}

// The Proxy trap count is folded into the checksum, so any cached read breaks the sum.
function runBoaToV8Accessors(host, proxy) {
  let sum = 0;
  for (let i = 0; i < 100; i++) {
    const a = host.next;
    host.next = (a + i) & 0xff;
    const b = host.next;
    const label = host.label;
    host.label = "n" + (i & 3);
    const p0 = proxy.alpha;
    const p1 = proxy.beta;
    const p2 = proxy.label;
    sum = (sum + a + b + label.length + p0 + p1 + p2.length) | 0;
  }
  return sum;
}

const BOA_ACCESSOR_TARGET_SOURCE = `"use strict"; (() => {
  const state = { base: ${V8_ACCESSOR_BASE}, calls: 0 };
  return {
    get next() {
      state.calls = (state.calls + 1) & 0xffff;
      return (state.base + state.calls) | 0;
    },
    set next(v) {
      state.base = v & 0xffff;
    },
    get label() {
      return "v" + (state.base & 7);
    },
    set label(v) {
      state.base = (state.base + v.length) & 0xffff;
    },
    reset() {
      state.base = ${V8_ACCESSOR_BASE};
      state.calls = 0;
    },
  };
})()`;

function makeBoaAccessorTargetRef() {
  const state = { base: V8_ACCESSOR_BASE, calls: 0 };
  return {
    get next() {
      state.calls = (state.calls + 1) & 0xffff;
      return (state.base + state.calls) | 0;
    },
    set next(v) {
      state.base = v & 0xffff;
    },
    get label() {
      return "v" + (state.base & 7);
    },
    set label(v) {
      state.base = (state.base + v.length) & 0xffff;
    },
    reset() {
      state.base = V8_ACCESSOR_BASE;
      state.calls = 0;
    },
  };
}

function runV8ToBoaAccessors(target) {
  let sum = 0;
  for (let i = 0; i < 100; i++) {
    const a = target.next;
    target.next = (a + i) & 0xff;
    const b = target.next;
    const label = target.label;
    target.label = "n" + (i & 3);
    sum = (sum + a + b + label.length) | 0;
  }
  return sum;
}

function makeV8DomTree() {
  class MockElement {
    constructor(tagName, attrs) {
      this._tag = String(tagName).toUpperCase();
      this._attrs = Object.assign({}, attrs);
      this._style = { left: "0px" };
      this._children = [];
    }
    _brand() {
      if (!(this instanceof MockElement)) throw new TypeError("Illegal invocation");
    }
    get tagName() {
      this._brand();
      return this._tag;
    }
    get id() {
      this._brand();
      return this._attrs.id || "";
    }
    get className() {
      this._brand();
      return this._attrs.class || "";
    }
    get attributes() {
      this._brand();
      return this._attrs;
    }
    get style() {
      this._brand();
      return this._style;
    }
    get children() {
      this._brand();
      return this._children;
    }
    getAttribute(name) {
      this._brand();
      const value = this._attrs[name];
      return value === undefined ? null : value;
    }
    setAttribute(name, value) {
      this._brand();
      this._attrs[name] = String(value);
    }
  }
  const root = new MockElement("div", { id: "root", class: "container" });
  for (let i = 0; i < 6; i++) {
    const child = new MockElement("span", { id: "c" + i, class: "item" });
    child._style.left = i * 2 + "px";
    root._children.push(child);
  }
  const reset = () => {
    root._attrs.id = "root";
    root._attrs.class = "container";
    root._style.left = "0px";
    for (let i = 0; i < root._children.length; i++) {
      const child = root._children[i];
      child._attrs.id = "c" + i;
      child._attrs.class = "item";
      delete child._attrs["data-i"];
      child._style.left = i * 2 + "px";
    }
  };
  return { root, reset };
}

function runBoaToV8Dom(root) {
  let sum = 0;
  for (let i = 0; i < 40; i++) {
    const children = root.children;
    const count = children.length;
    root.setAttribute("class", "iter-" + (i & 3));
    root.style.left = 1 + (i & 7) + "px";
    const attrs = root.attributes;
    const tagLen = root.tagName.length;
    const idLen = root.id.length;
    const clsLen = root.className.length;
    const attrClassLen = root.getAttribute("class").length;
    const attrObjClassLen = attrs.class.length;
    const leftLen = root.style.left.length;
    sum = (sum + tagLen + idLen + clsLen + attrClassLen + attrObjClassLen + leftLen + count) | 0;
    for (let j = 0; j < count; j++) {
      const child = children[j];
      const ctag = child.tagName;
      const cid = child.id;
      const cclass = child.className;
      const cget = child.getAttribute("class");
      const cattrs = child.attributes;
      child.setAttribute("data-i", i * 10 + j);
      child.style.left = ((i + j) & 15) + "px";
      const cval = child.getAttribute("data-i");
      const cobjVal = cattrs["data-i"];
      sum =
        (sum +
          ctag.length +
          cid.length +
          cclass.length +
          cget.length +
          cval.length +
          cobjVal.length +
          child.style.left.length) |
        0;
    }
  }
  return sum;
}

const BOA_COVERAGE_HARNESS_SOURCE = `"use strict"; (() => {
  const repeatChar = ${repeatChar};
  const mul4 = ${mul4};
  const boaToV8Strings = ${runBoaToV8Strings};
  const boaToV8ConstructVarargs = ${runBoaToV8ConstructVarargs};
  const boaToV8ProtoOps = ${runBoaToV8ProtoOps};
  const boaToV8TypedArrays = ${runBoaToV8TypedArrays};
  const boaToV8Accessors = ${runBoaToV8Accessors};
  const boaToV8Dom = ${runBoaToV8Dom};
  return {
    boaToV8Strings,
    boaToV8ConstructVarargs,
    boaToV8ProtoOps,
    boaToV8TypedArrays,
    boaToV8Accessors,
    boaToV8Dom,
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

  const expectedStrings = (() => {
    const host = makeV8StringHost();
    const boa = { long: BOA_STRING_LONG, wide: BOA_STRING_WIDE, short: "seed", dyn: "" };
    const boaPart = runBoaToV8Strings(host);
    const v8Part = runV8ToBoaStrings(boa);
    return (boaPart + Math.imul(v8Part, 31)) | 0;
  })();
  run(
    "js.bridge-strings",
    (state) => {
      state.host.dynamic = "seed";
      state.host.long = STRING_LONG_SEED;
      state.host.wide = STRING_WIDE_SEED;
      const boaPart = state.harness.boaToV8Strings(state.host);
      const v8Part = runV8ToBoaStrings(state.boaTarget);
      state.result = (boaPart + Math.imul(v8Part, 31)) | 0;
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          host: makeV8StringHost(),
          boaTarget: core.ks_eval_page(BOA_STRING_TARGET_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(result === expectedStrings, `js.bridge-strings: ${result} !== ${expectedStrings}`),
      batch: 4,
    },
  );

  const expectedConstructVarargs = (() => {
    const boaPart = runBoaToV8ConstructVarargs(makeV8ConstructHost());
    const v8Part = runV8ToBoaConstructVarargs(makeBoaConstructTargetsRef());
    return (boaPart + Math.imul(v8Part, 31)) | 0;
  })();
  run(
    "js.bridge-construct-varargs",
    (state) => {
      const boaPart = state.harness.boaToV8ConstructVarargs(state.host);
      const v8Part = runV8ToBoaConstructVarargs(state.targets);
      state.result = (boaPart + Math.imul(v8Part, 31)) | 0;
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          host: makeV8ConstructHost(),
          targets: core.ks_eval_page(BOA_CONSTRUCT_TARGETS_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedConstructVarargs,
          `js.bridge-construct-varargs: ${result} !== ${expectedConstructVarargs}`,
        ),
      batch: 4,
    },
  );

  const expectedProtoOps = (() => {
    const boaPart = runBoaToV8ProtoOps(makeV8ProtoFixture());
    const v8Part = runV8ToBoaProtoOps(makeBoaProtoTargetsRef());
    return (boaPart + Math.imul(v8Part, 31)) | 0;
  })();
  run(
    "js.bridge-proto-ops",
    (state) => {
      const boaPart = state.harness.boaToV8ProtoOps(state.host);
      const v8Part = runV8ToBoaProtoOps(state.targets);
      state.result = (boaPart + Math.imul(v8Part, 31)) | 0;
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          host: makeV8ProtoFixture(),
          targets: core.ks_eval_page(BOA_PROTO_TARGETS_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedProtoOps,
          `js.bridge-proto-ops: ${result} !== ${expectedProtoOps}`,
        ),
      batch: 4,
    },
  );

  const expectedTypedArrayBulk = runBoaToV8TypedArrays(makeV8TypedArrayFixture().host);
  run(
    "js.bridge-typedarray-bulk",
    (state) => {
      state.fixture.reset();
      state.result = state.harness.boaToV8TypedArrays(state.fixture.host);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          fixture: makeV8TypedArrayFixture(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedTypedArrayBulk,
          `js.bridge-typedarray-bulk: ${result} !== ${expectedTypedArrayBulk}`,
        ),
      batch: 4,
    },
  );

  const expectedV8ToBoaEnumIndex = (() => {
    const targets = makeBoaEnumIndexTargetsRef();
    targets.reset();
    return runV8ToBoaEnumIndex(targets);
  })();
  run(
    "js.bridge-v8-to-boa-enum-index",
    (state) => {
      state.targets.reset();
      state.result = runV8ToBoaEnumIndex(state.targets);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          targets: core.ks_eval_page(BOA_ENUM_INDEX_TARGETS_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedV8ToBoaEnumIndex,
          `js.bridge-v8-to-boa-enum-index: ${result} !== ${expectedV8ToBoaEnumIndex}`,
        ),
      batch: 4,
    },
  );

  const expectedAccessors = (() => {
    const host = makeV8AccessorHost();
    const proxyFixture = makeV8CountingProxy();
    const boaTarget = makeBoaAccessorTargetRef();
    const boaPart = runBoaToV8Accessors(host, proxyFixture.proxy);
    const v8Part = runV8ToBoaAccessors(boaTarget);
    return (boaPart + Math.imul(v8Part, 31) + proxyFixture.state.calls) | 0;
  })();
  run(
    "js.bridge-accessors",
    (state) => {
      state.host.base = V8_ACCESSOR_BASE;
      state.host.calls = 0;
      state.proxyFixture.state.calls = 0;
      state.boaTarget.reset();
      const boaPart = state.harness.boaToV8Accessors(state.host, state.proxyFixture.proxy);
      const v8Part = runV8ToBoaAccessors(state.boaTarget);
      state.result = (boaPart + Math.imul(v8Part, 31) + state.proxyFixture.state.calls) | 0;
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          host: makeV8AccessorHost(),
          proxyFixture: makeV8CountingProxy(),
          boaTarget: core.ks_eval_page(BOA_ACCESSOR_TARGET_SOURCE),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedAccessors,
          `js.bridge-accessors: ${result} !== ${expectedAccessors}`,
        ),
      batch: 4,
    },
  );

  const expectedDomLike = (() => {
    const dom = makeV8DomTree();
    return runBoaToV8Dom(dom.root);
  })();
  run(
    "js.bridge-dom-like",
    (state) => {
      state.dom.reset();
      state.result = state.harness.boaToV8Dom(state.dom.root);
      return state.result;
    },
    {
      setup() {
        ensureBridgeInternals();
        return {
          harness: core.ks_eval_page(BOA_COVERAGE_HARNESS_SOURCE),
          dom: makeV8DomTree(),
          result: 0,
        };
      },
      verify: ({ result }) =>
        check(
          result === expectedDomLike,
          `js.bridge-dom-like: ${result} !== ${expectedDomLike}`,
        ),
      batch: 4,
    },
  );
}
