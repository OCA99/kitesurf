// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { stripTypeScriptTypes } from "node:module";
import { createContext, runInContext } from "node:vm";

const GLUE = "export function import1(a,b,c,d){globalThis.__ks_state.fetchResource(a,b,c,d)}";
const HOST_META_IDX = 4; // 16-byte static offset >>> 2
const V8_META_IDX = 6;
const LEASE_FLAGS_IDX = HOST_META_IDX + 4;
const LEASE_STATE_IDX = HOST_META_IDX + 5;
const LEASE_EPOCH_IDX = HOST_META_IDX + 6;
const PREHYDRATE_BYTE_OFFSET = 640;
const PREHYDRATE_IDX = PREHYDRATE_BYTE_OFFSET / 4;
const U32 = 4294967296;
const PLAN_BUF_WORDS = 175;

function setLeaseFlags(state, flags) {
  state.memory[LEASE_FLAGS_IDX] = flags;
}

function packMeta(tag, handle) {
  const hi = handle >= U32 ? Math.floor(handle / U32) : 0;
  return [(hi << 4) | tag, handle >>> 0];
}

function readMeta(state, idx) {
  const w0 = state.memory[idx];
  const lo = state.memory[idx + 1];
  return { tag: w0 & 15, gen: w0 >>> 4, handle: lo + (w0 >>> 4) * U32 };
}

function writeMeta(state, idx, tag, handle) {
  const [tagWord, lowWord] = packMeta(tag, handle);
  state.memory[idx] = tagWord;
  state.memory[idx + 1] = lowWord;
}

function loadBridgePreamble(options = {}) {
  const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  const marker = "const preamble = `// BRIDGE-TRAMP-MARKER-v1";
  const start = source.indexOf(marker) + "const preamble = `".length;
  const end = source.indexOf("`;", start);
  assert.ok(start > 0 && end > start, "BRIDGE-TRAMP preamble found");
  const preamble = source.slice(start, end);
  const names = [
    "__ksBridgeGlobal",
    "__ks_bridge_maps",
    "__ksV8Mirror",
    "__ks_v8_mirror_set",
    "__ks_v8_take_and_pin",
    "__ks_v8_mirror_del",
    "__ks_v8_mirror_clear",
    "__ks_v8_key_set",
    "__ks_v8_str_set",
    "__ksBoaKeys",
    "__ksBoaKeyIds",
    "__ksIdToStr",
    "__ksStrToId",
    "__ksDecodeAscii",
    "__ksMaybeAutoInternV8Str",
    "__ksCallScalarVal",
    "__ksPackHostRet",
    "__ks_host_take_val",
    "__ks_host_clear_val",
    "__ksV8Ret",
    "__ks_v8_boa_slot_set",
    "__ks_v8_boa_slot_deref",
    "__ks_bridge_set_handler",
    "__ks_bridge_set_intrinsic_protos",
    "__ks_bridge_set_fr",
    "__ks_v8_get_id",
    "__ks_v8_get_id_direct",
    "__ks_v8_get_id_direct_flush",
    "__ks_v8_get_id_lease",
    "__ks_v8_probe_fn_plan",
    "__ks_v8_revalidate_slot",
    "__ksCheckProtoBrand",
    "__ks_v8_flush_dirty_batch",
    "__ks_v8_index_snapshot",
    "__ks_v8_index_flush",
    "__ks_v8_ta_writeback",
    "__ks_v8_ta_subarray",
    "__ks_v8_ta_set",
    "__ks_v8_arr_writeback",
    "__ks_v8_enum_snapshot",
    "__ks_v8_has_id",
    "__ks_v8_del_id",
    "__ks_v8_get_proto",
    "__ks_boa_lease_flush_dirty",
    "__ksBridgeTrapOwnKeys",
    "__ksBridgeTrapGetOwnPropertyDescriptor",
    "__ksBridgeTrapGetPrototypeOf",
    "__ksLeaseEnsure",
    "__ksTrackedProxies",
    "__ksProxyWrapper",
    "__ksProxyTrackingActive",
    "__ks_v8_get_idx",
    "__ks_v8_set_idx",
    "__ks_v8_set_id",
    "__ks_v8_set_id_str_id",
    "__ks_v8_set_id_str_buf",
    "__ks_v8_set_idx_val",
    "__ks_v8_set_id_val",
    "__ks_v8_call0",
    "__ks_v8_call1",
    "__ks_v8_call2",
    "__ks_v8_call3",
    "__ks_v8_call_s0",
    "__ks_v8_call_s1",
    "__ks_v8_call_s2",
    "__ks_v8_call_s3",
    "__ks_v8_call_s4",
    "__ks_v8_call_s5",
    "__ks_v8_construct_s0",
    "__ks_v8_construct_s1",
    "__ks_v8_construct_s2",
    "__ks_v8_construct_s3",
    "__ks_v8_materialize_lazy",
    "__ks_v8_call_method0",
    "__ks_v8_call_method1",
    "__ks_v8_call_method2",
    "__ks_v8_call_method3",
    "__ks_v8_call_method_s1",
    "__ks_v8_call_method_s2",
    "__ks_v8_call_method_s3",
    "__ks_v8_call_method_s4",
    "__ks_v8_call_method_s5",
    "__ks_v8_own_enum_keys_buf",
    "__ksThrowStash",
    "__ksThrowRet",
    "__ksThrowSet",
    "__ksScalarTag",
    "__ks_v8_is_enum_id",
    "__ks_v8_is_enum_idx",
    "__ks_v8_gopd_pack_id",
    "__ks_v8_gopd_pack_idx",
    "__ks_v8_own_keys_str_slot",
    "__ks_v8_own_keys_str",
    "__ks_v8_for_in_keys",
    "__ksTargetHandles",
    "__ksOurV8",
    "__ksV8BoaCache",
    "__ksV8FnHandles",
    "__ksV8FnPlanId",
    "__ksV8ProtoObjs",
    "__ksV8MirrorSlots",
    "__ksBridgeTrapGet",
    "__ksBridgeTrapSet",
    "__ksBridgeTrapHas",
    "__ksShellSelf",
    "__ksAttachShellLease",
    "__ks_bridge_tramp_shims",
    "__ks_bridge_proxy_traps",
    "__ksBoaLease",
    "__ksDirtyLeases",
    "__ksClearBoaLeases",
    "__ksFlushBoaLeases",
    "__ksFlushDirtyLeases",
    "__ks_boa_lease_flush",
    "__ksBoaSlotRefs",
    "__ksBoaSlotGens",
    "__ksKeyIdObj",
    "__ksInternKey",
    "__ksPrehydrateIdx",
    "__ksApplyPrehydrate",
    "__ksMaybeApplyPrehydrate",
    "__ksDecodeSmallPlan",
    "__ksRunSmallPlan",
    "__ksPlanBail",
    "__ksJsPlans",
    "__ksJsCtorPlans",
    "__ksLazyPeekSym",
    "__ksMaterializeProxy",
    "__ks_boa_lease_delete_key",
    "__ksTryExportFnPlan",
    "__ksTryExportAccPlan",
    "__ksPlanShouldRetry",
  ];
  if (options.ascii) names.push("__ks_str_to_ascii_buf", "__ks_str_from_ascii_buf");
  const state = {
    memory: new Uint32Array(4096),
    metaOffset: 16,
    keysOffset: 64,
    scratchOffset: 1024,
    lvIdxOffset: 10240,
    constructPackOffset: 3328,
    prehydrateOffset: PREHYDRATE_BYTE_OFFSET,
    planOffset: 14336,
    stringOffset: 4096,
    proxyTrackingActive: false,
    calls: [],
    fns: {
      takeRet: () => undefined,
      shimGet: () => 0,
      shimGetId: () => 0,
      shimSet: () => true,
      shimSetId: () => 1,
      setIdStrId: () => 1,
      setIdStrBuf: () => 1,
      shimHas: () => false,
      shimOwnKeys: () => [],
      shimGopd: () => undefined,
      shimGetProto: () => null,
      shimIndexSnapshot: () => 0,
      shimIndexFlush: () => 1,
      callVar: () => undefined,
      call0: () => 0,
      call1: () => 0,
      call2: () => 0,
      call3: () => 0,
      callS0: () => 0,
      callS1: () => 0,
      callS2: () => 0,
      callS3: () => 0,
      callS4: () => 0,
      callS5: () => 0,
      methodVar: () => undefined,
      method0: () => 0,
      method1: () => 0,
      method2: () => 0,
      method3: () => 0,
      methodS0: () => 0,
      methodS1: () => 0,
      methodS2: () => 0,
      methodS3: () => 0,
      constructVar: () => undefined,
      constructS0: () => 0,
      constructS1: () => 0,
      constructS2: () => 0,
      constructS3: () => 0,
    },
  };
  assert.ok((state.planOffset >>> 2) + PLAN_BUF_WORDS <= state.memory.length);
  const stub = (name) => (...args) => {
    state.calls.push({ name, args });
    return state.fns[name](...args);
  };
  const wasm = {
    ks_bridge_ret_meta_ptr: () => {
      if (options.metaPtr) options.metaPtr(state);
      return state.metaOffset;
    },
    ks_bridge_key_buf_ptr: () => state.keysOffset,
    ks_bridge_idx_scratch_ptr: () => state.scratchOffset,
    ks_bridge_shim_idx_ptr: () => state.lvIdxOffset,
    ks_bridge_construct_pack_ptr: () => state.constructPackOffset,
    ks_bridge_prehydrate_ptr: () => state.prehydrateOffset,
    ...options.rawWasm,
  };
  if (options.ascii) wasm.ks_bridge_str_buf_ptr = () => state.stringOffset;
  const getUint32ArrayMemory0 = () => state.memory;
  const getUint8ArrayMemory0 = () => new Uint8Array(state.memory.buffer);
  const savedProxyDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  let proxyTrackingActive = false;
  let env;
  try {
    env = new Function(
      "wasm",
      "getUint32ArrayMemory0",
      "getUint8ArrayMemory0",
      "ks_bridge_take_ret",
      "ks_bridge_shim_get",
      "ks_bridge_shim_get_id",
      "ks_bridge_shim_set",
      "ks_bridge_shim_set_id",
      "ks_bridge_set_id_str_id",
      "ks_bridge_set_id_str_buf",
      "ks_bridge_shim_has",
      "ks_bridge_shim_own_keys",
      "ks_bridge_shim_gopd",
      "ks_bridge_shim_get_proto",
      "ks_bridge_shim_index_snapshot",
      "ks_bridge_shim_index_flush",
      "ks_bridge_call_var",
      "ks_bridge_call0",
      "ks_bridge_call1",
      "ks_bridge_call2",
      "ks_bridge_call3",
      "ks_bridge_call_s0",
      "ks_bridge_call_s1",
      "ks_bridge_call_s2",
      "ks_bridge_call_s3",
      "ks_bridge_call_s4",
      "ks_bridge_call_s5",
      "ks_bridge_method_var",
      "ks_bridge_method0",
      "ks_bridge_method1",
      "ks_bridge_method2",
      "ks_bridge_method3",
      "ks_bridge_method_s0",
      "ks_bridge_method_s1",
      "ks_bridge_method_s2",
      "ks_bridge_method_s3",
      "ks_bridge_construct_var",
      "ks_bridge_construct_s0",
      "ks_bridge_construct_s1",
      "ks_bridge_construct_s2",
      "ks_bridge_construct_s3",
      `${preamble}\nreturn { ${names.join(", ")} };`,
    )(
      wasm,
      getUint32ArrayMemory0,
      getUint8ArrayMemory0,
      stub("takeRet"),
      stub("shimGet"),
      stub("shimGetId"),
      stub("shimSet"),
      stub("shimSetId"),
      stub("setIdStrId"),
      stub("setIdStrBuf"),
      stub("shimHas"),
      stub("shimOwnKeys"),
      stub("shimGopd"),
      stub("shimGetProto"),
      stub("shimIndexSnapshot"),
      stub("shimIndexFlush"),
      stub("callVar"),
      stub("call0"),
      stub("call1"),
      stub("call2"),
      stub("call3"),
      stub("callS0"),
      stub("callS1"),
      stub("callS2"),
      stub("callS3"),
      stub("callS4"),
      stub("callS5"),
      stub("methodVar"),
      stub("method0"),
      stub("method1"),
      stub("method2"),
      stub("method3"),
      stub("methodS0"),
      stub("methodS1"),
      stub("methodS2"),
      stub("methodS3"),
      stub("constructVar"),
      stub("constructS0"),
      stub("constructS1"),
      stub("constructS2"),
      stub("constructS3"),
    );
    proxyTrackingActive = env.__ksProxyTrackingActive;
  } finally {
    if (!options.keepProxy) {
      if (savedProxyDesc) {
        Reflect.defineProperty(globalThis, "Proxy", savedProxyDesc);
      } else {
        delete globalThis.Proxy;
      }
    }
  }
  state.proxyTrackingActive = proxyTrackingActive;
  return { env, state };
}

test("ASCII scratch round-trips and refreshes after memory replacement", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const value = "a\0z".repeat(300);
  assert.equal(env.__ks_str_to_ascii_buf(value), value.length);
  assert.equal(env.__ks_str_from_ascii_buf(value.length), value);
  assert.ok(Number.isNaN(env.__ksPackHostRet(value)));
  assert.equal(readMeta(state, HOST_META_IDX).handle, value.length);
  assert.equal(env.__ks_host_take_val(), undefined);
  assert.equal(env.__ks_str_to_ascii_buf("other transfer"), 14);
  assert.equal(
    new TextDecoder().decode(new Uint8Array(state.memory.buffer, state.stringOffset, value.length)),
    value,
  );
  assert.equal(env.__ks_str_to_ascii_buf("x".repeat(2048)), 2048);
  assert.equal(env.__ks_str_from_ascii_buf(2048), "x".repeat(2048));

  for (const text of ["", "é", "\ud800", "😀", "x".repeat(2049)]) {
    assert.equal(env.__ks_str_to_ascii_buf(text), 0);
  }
  for (const text of ["é", "\ud800", "\udc00", "😀", "é".repeat(1024)]) {
    env.__ksPackHostRet(text);
    assert.equal(readMeta(state, HOST_META_IDX).handle, 0x8000 | text.length);
    assert.deepEqual(
      Array.from(new Uint16Array(state.memory.buffer, state.stringOffset, text.length)),
      Array.from({ length: text.length }, (_, i) => text.charCodeAt(i)),
    );
    assert.equal(env.__ks_host_take_val(), undefined);
  }
  env.__ksPackHostRet("");
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0x4000 });
  assert.equal(env.__ks_host_take_val(), undefined);
  for (const text of ["é".repeat(1025)]) {
    env.__ksPackHostRet(text);
    assert.equal(readMeta(state, HOST_META_IDX).handle, 0);
    assert.equal(env.__ks_host_take_val(), text);
  }

  const memory = new WebAssembly.Memory({ initial: 1 });
  state.memory = new Uint32Array(memory.buffer);
  assert.equal(env.__ks_str_to_ascii_buf("old"), 3);
  memory.grow(1);
  state.memory = new Uint32Array(memory.buffer);
  assert.equal(env.__ks_str_to_ascii_buf("fresh"), 5);
  assert.equal(env.__ks_str_from_ascii_buf(5), "fresh");
  env.__ksPackHostRet("\ud800");
  assert.equal(new Uint16Array(memory.buffer, state.stringOffset, 1)[0], 0xd800);

  const charCodeAt = String.prototype.charCodeAt;
  try {
    String.prototype.charCodeAt = () => 0;
    env.__ksPackHostRet("\ud800");
    assert.equal(new Uint16Array(memory.buffer, state.stringOffset, 1)[0], 0xd800);
  } finally {
    String.prototype.charCodeAt = charCodeAt;
  }

  const original = Object.getOwnPropertyDescriptor(Uint8Array.prototype, "constructor");
  let observed = false;
  Object.defineProperty(Uint8Array.prototype, "constructor", {
    configurable: true,
    get() {
      observed = true;
      return Uint8Array;
    },
  });
  try {
    assert.equal(env.__ks_str_to_ascii_buf("private"), 7);
    assert.equal(env.__ks_str_from_ascii_buf(7), "private");
    assert.equal(observed, false);
  } finally {
    Object.defineProperty(Uint8Array.prototype, "constructor", original);
  }
});

test("direct string setters preserve UTF-16, failed writes and thrown setters", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const object = {};
  env.__ks_v8_mirror_set(1, object);
  env.__ks_v8_key_set(1, "value");
  env.__ks_v8_str_set(2, "interned");
  assert.ok([0, 1].includes(env.__ks_v8_set_id_str_id(1, 1, 2)));
  assert.equal(object.value, "interned");
  const ptr = state.stringOffset + 2048;
  for (const text of ["", "a\0z", "é", "\ud800", "😀", "😀".repeat(256)]) {
    let flag;
    if (/^[\x00-\x7f]*$/.test(text)) {
      new Uint8Array(state.memory.buffer, ptr, text.length).set(new TextEncoder().encode(text));
      flag = text.length;
    } else {
      const units = new Uint16Array(state.memory.buffer, ptr, text.length);
      for (let i = 0; i < text.length; i++) units[i] = text.charCodeAt(i);
      flag = 0x8000 | text.length;
    }
    assert.ok([0, 1].includes(env.__ks_v8_set_id_str_buf(1, 1, flag)));
    assert.equal(object.value, text);
  }
  Object.defineProperty(object, "value", { value: "", writable: false, configurable: true });
  assert.ok([2, 3].includes(env.__ks_v8_set_id_str_id(1, 1, 2)));
  const error = new Error("setter");
  Object.defineProperty(object, "value", { set() { throw error; }, configurable: true });
  assert.ok(Number.isNaN(env.__ks_v8_set_id_str_id(1, 1, 2)));
  assert.equal(env.__ks_host_take_val(), error);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);

  Object.defineProperty(object, "value", {
    set(value) {
      assert.equal(value, "interned");
      const grown = new Uint32Array(state.memory.length * 2);
      grown.set(state.memory);
      state.memory = grown;
    },
    configurable: true,
  });
  const oldMemory = state.memory;
  oldMemory[LEASE_FLAGS_IDX] = 0;
  assert.equal(env.__ks_v8_set_id_str_id(1, 1, 2), 1);
  assert.notEqual(state.memory, oldMemory);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
  assert.equal(oldMemory[LEASE_FLAGS_IDX], 0);

  const units = new Uint16Array(state.memory.buffer, ptr, 3);
  units.set([0xd83d, 0xde00, 0xd800]);
  Object.defineProperty(object, "value", {
    set(value) {
      assert.equal(value, "😀\ud800");
      const grown = new Uint32Array(state.memory.length * 2);
      grown.set(state.memory);
      state.memory = grown;
    },
    configurable: true,
  });
  const beforeFlush = state.memory;
  beforeFlush[LEASE_FLAGS_IDX] = 0;
  assert.equal(env.__ks_v8_set_id_str_buf(1, 1, 0x8000 | 3), 1);
  assert.notEqual(state.memory, beforeFlush);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
  assert.equal(beforeFlush[LEASE_FLAGS_IDX], 0);
});

test("short ASCII decode uses direct fromCharCode and preserves bytes", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const mem = new Uint8Array(state.memory.buffer);
  const samples = [
    [0],
    [65, 0],
    [1, 2, 3],
    [255, 127, 0, 65],
    [10, 20, 30, 40, 50],
    [97, 98, 99, 100, 101, 102],
    [1, 2, 3, 4, 5, 6, 7],
    [128, 129, 130, 131, 132, 133, 134, 135],
  ];
  for (let len = 1; len <= 8; len++) {
    const offset = len * 16;
    const bytes = samples[len - 1];
    for (let i = 0; i < len; i++) mem[state.stringOffset + offset + i] = bytes[i];
    assert.equal(env.__ksDecodeAscii(offset, len), String.fromCharCode(...bytes), `len ${len}`);
  }
  for (const len of [9, 12, 32]) {
    const offset = 512 + len;
    const bytes = Array.from({ length: len }, (_, i) => (i * 37 + len) & 0xff);
    mem.set(bytes, state.stringOffset + offset);
    assert.equal(env.__ksDecodeAscii(offset, len), String.fromCharCode(...bytes), `len ${len}`);
  }
  const longLen = 257;
  const longOffset = 1024;
  const longBytes = Array.from({ length: longLen }, (_, i) => (i * 37 + longLen) & 0x7f);
  mem.set(longBytes, state.stringOffset + longOffset);
  assert.equal(
    env.__ksDecodeAscii(longOffset, longLen),
    String.fromCharCode(...longBytes),
  );
  assert.equal(env.__ksDecodeAscii(0, 0), "");
});

test("V8 string interning filters one-shot strings and uses ids 513 to 1024", () => {
  const { env } = loadBridgePreamble();
  assert.equal(env.__ksMaybeAutoInternV8Str(""), 0);
  assert.equal(env.__ksMaybeAutoInternV8Str("x".repeat(257)), 0);
  assert.equal(env.__ksMaybeAutoInternV8Str("alpha"), 0);
  assert.equal(env.__ksMaybeAutoInternV8Str("alpha"), 513);
  assert.equal(env.__ksIdToStr[513], "alpha");
  assert.equal(env.__ksStrToId.get("alpha"), 513);
  assert.equal(env.__ksMaybeAutoInternV8Str("alpha"), 514);
  assert.equal(env.__ksIdToStr[514], "alpha");
  assert.equal(env.__ksIdToStr[512], undefined);

  let expect = 515;
  for (let n = 0; expect <= 1024; n++) {
    const s = "cap-" + n;
    assert.equal(env.__ksMaybeAutoInternV8Str(s), 0);
    assert.equal(env.__ksMaybeAutoInternV8Str(s), expect);
    expect += 1;
  }
  assert.equal(expect, 1025);
  assert.equal(env.__ksIdToStr[1024], "cap-509");
  assert.equal(env.__ksMaybeAutoInternV8Str("after-cap"), 0);
  assert.equal(env.__ksMaybeAutoInternV8Str("after-cap"), 0);
  assert.equal(env.__ksIdToStr[1025], undefined);
});

test("host string returns piggyback a V8 intern id on the second sight", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  assert.ok(Number.isNaN(env.__ksPackHostRet("short")));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 5 });
  assert.ok(Number.isNaN(env.__ksPackHostRet("short")));
  assert.deepEqual(readMeta(state, HOST_META_IDX), {
    tag: 5,
    gen: 0,
    handle: (513 << 16) | 5,
  });
  assert.equal(env.__ks_host_take_val(), undefined);
  assert.equal(env.__ksIdToStr[513], "short");
  assert.equal(env.__ksStrToId.get("short"), 513);

  const wide = "é";
  assert.ok(Number.isNaN(env.__ksPackHostRet(wide)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0x8001 });
  assert.ok(Number.isNaN(env.__ksPackHostRet(wide)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), {
    tag: 5,
    gen: 0,
    handle: (514 << 16) | 0x8001,
  });
  assert.equal(env.__ksIdToStr[514], "é");
});

test("direct string setter registers a piggybacked intern id even when the setter throws", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const object = {};
  env.__ks_v8_mirror_set(1, object);
  env.__ks_v8_key_set(1, "value");
  const ptr = state.stringOffset + 2048;
  new Uint8Array(state.memory.buffer, ptr, 5).set([104, 101, 108, 108, 111]);
  assert.ok([0, 1].includes(env.__ks_v8_set_id_str_buf(1, 1, 5 | (7 << 17))));
  assert.equal(object.value, "hello");
  assert.equal(env.__ksIdToStr[7], "hello");
  assert.equal(env.__ksStrToId.get("hello"), 7);

  const units = new Uint16Array(state.memory.buffer, ptr, 2);
  units.set([0xd83d, 0xde00]);
  assert.ok([0, 1].includes(env.__ks_v8_set_id_str_buf(1, 1, 0x8002 | (9 << 17))));
  assert.equal(object.value, "😀");
  assert.equal(env.__ksIdToStr[9], "😀");

  const error = new Error("setter");
  Object.defineProperty(object, "value", {
    set() {
      throw error;
    },
    configurable: true,
  });
  new Uint16Array(state.memory.buffer, ptr, 1).set([0x41]);
  assert.ok(Number.isNaN(env.__ks_v8_set_id_str_buf(1, 1, 0x8001 | (11 << 17))));
  assert.equal(env.__ksIdToStr[11], "A");
  assert.equal(env.__ksStrToId.get("A"), 11);
  assert.equal(env.__ks_host_take_val(), error);
});

test("scalar string args register piggybacked intern ids and decode both widths", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const base = state.stringOffset;
  new Uint8Array(state.memory.buffer, base, 5).set([104, 101, 108, 108, 111]);
  const ascii = env.__ksCallScalarVal(10, 6 * U32 + 5);
  assert.equal(ascii, "hello");
  assert.equal(env.__ksIdToStr[6], "hello");
  assert.equal(env.__ksStrToId.get("hello"), 6);

  new Uint16Array(state.memory.buffer, base + 16, 3).set([0xd800, 0x41, 0x42]);
  const wide = env.__ksCallScalarVal(11, 7 * U32 + (16 << 16) + 3);
  assert.equal(wide, "\ud800AB");
  assert.equal(env.__ksIdToStr[7], "\ud800AB");
  assert.equal(env.__ksCallScalarVal(10, 5), "hello");
  assert.equal(env.__ksIdToStr[8], undefined);
});

test("scalar method calls decode mixed scratch strings before re-entrant getters", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const base = state.stringOffset;
  new Uint8Array(state.memory.buffer, base, 3).set([65, 0, 66]);
  new Uint16Array(state.memory.buffer, base + 4, 3).set([0xd83d, 0xde00, 0xd800]);
  const seen = [];
  env.__ks_v8_mirror_set(1, {
    get method() {
      const grown = new Uint32Array(state.memory.length * 2);
      grown.set(state.memory);
      state.memory = grown;
      new Uint8Array(grown.buffer, base, 12).fill(0);
      return (...args) => { seen.push(args); return 7; };
    },
  });
  env.__ks_v8_key_set(1, "method");
  assert.equal(env.__ks_v8_call_method_s3(1, 1, 10 | (11 << 4) | (10 << 8),
    3, (4 << 16) | 3, 8 << 16), 7);
  assert.deepEqual(seen, [["A\0B", "😀\ud800", ""]]);
});

test("scratch string calls preserve scalar arguments and missing-slot behavior", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const base = state.stringOffset;
  new Uint8Array(state.memory.buffer, base + 8, 5).set([104, 101, 108, 108, 111]);
  let calls = 0;
  let reads = 0;
  env.__ks_v8_mirror_set(1, {
    get method() {
      reads++;
      return (text, number) => { calls++; return text === "hello" && number === 42 ? 1 : 0; };
    },
  });
  env.__ks_v8_key_set(1, "method");
  assert.equal(env.__ks_v8_call_method_s2(1, 1, 10 | (4 << 4), (8 << 16) | 5, 42), 1);
  assert.ok(Number.isNaN(env.__ks_v8_call_method_s2(1, 1, 10 | (12 << 4), (8 << 16) | 5, 999)));
  assert.equal(calls, 1);
  assert.equal(reads, 1);
});

test("string proxy writes use raw scalar exports and preserve code units", () => {
  let state;
  const seen = [];
  const rawWasm = {
    ks_bridge_shim_get_id: () => 0,
    ks_bridge_set_id_str_id: (handle, key, id) => {
      seen.push([handle, key, id]);
      return 1;
    },
    ks_bridge_set_id_str_buf: (handle, key, flag) => {
      const len = flag & 0x7fff;
      const ptr = state.stringOffset + 2048;
      const units = flag & 0x8000
        ? Array.from(new Uint16Array(state.memory.buffer, ptr, len))
        : Array.from(new Uint8Array(state.memory.buffer, ptr, len));
      seen.push([handle, key, flag, units]);
      return 1;
    },
  };
  const loaded = loadBridgePreamble({ ascii: true, rawWasm });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  const target = targetForHandle(env, 17);
  const key = internKeyId(env, "value");
  env.__ks_v8_str_set(5, "interned");
  assert.equal(env.__ksBridgeTrapSet(target, "value", "interned", undefined), true);
  assert.deepEqual(seen.pop(), [17, key, 5]);
  for (const value of ["abc", "é", "\ud800", "😀"]) {
    assert.equal(env.__ksBridgeTrapSet(target, "value", value, undefined), true);
    const [handle, gotKey, flag, units] = seen.pop();
    assert.equal(handle, 17);
    assert.equal(gotKey, key);
    assert.equal(flag, value.length | (value === "abc" ? 0 : 0x8000));
    assert.deepEqual(units, Array.from({ length: value.length }, (_, i) => value.charCodeAt(i)));
  }
  state.fns.shimSet = () => true;
  assert.equal(env.__ksBridgeTrapSet(target, "value", "é".repeat(1025), undefined), true);
  assert.equal(state.calls.at(-1).name, "shimSet");
});

test("scalar slot misses do not call functions or evaluate method getters", () => {
  const { env, state } = loadBridgePreamble();
  let calls = 0;
  let gets = 0;
  env.__ks_v8_mirror_set(1, () => ++calls);
  env.__ks_v8_mirror_set(2, {
    get method() {
      gets++;
      return () => ++calls;
    },
  });
  env.__ks_v8_key_set(1, "method");
  const miss = [
    () => env.__ks_v8_call_s0(1, 12, 999),
    () => env.__ks_v8_call_s1(1, 12 << 4, 0, 999),
    () => env.__ks_v8_call_s2(1, 12 << 8, 0, 0, 999),
    () => env.__ks_v8_call_s3(1, 12 << 12, 0, 0, 0, 999),
    () => env.__ks_v8_call_method_s1(2, 1, 12, 999),
    () => env.__ks_v8_call_method_s2(2, 1, 12 << 4, 0, 999),
    () => env.__ks_v8_call_method_s3(2, 1, 12 << 8, 0, 0, 999),
  ];
  for (const invoke of miss) {
    assert.ok(Number.isNaN(invoke()));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 14, gen: 0, handle: 0x5a170001 });
  }
  assert.equal(calls, 0);
  assert.equal(gets, 0);
  assert.equal(env.__ks_v8_call_s1(1, 0, 0, 0), 1);
  const live = { live: true };
  env.__ks_v8_boa_slot_set(5, live);
  env.__ks_v8_mirror_set(3, (value) => value === live ? 7 : 0);
  assert.equal(env.__ks_v8_call_s1(3, 12 << 4, 0, 5), 7);
});

test("long scalar calls and constructors preserve arguments and avoid side effects on slot misses", () => {
  const { env, state } = loadBridgePreamble();
  let calls = 0;
  let gets = 0;
  class Example {
    constructor(...args) {
      calls++;
      this.args = args;
      this.newTarget = new.target;
    }
  }
  const obj = {
    get method() {
      gets++;
      return function (...args) {
        calls++;
        return this === obj ? args.length : -1;
      };
    },
  };
  env.__ks_v8_mirror_set(1, Example);
  env.__ks_v8_mirror_set(2, obj);
  env.__ks_v8_mirror_set(3, function (...args) { calls++; return args.length; });
  env.__ks_v8_key_set(1, "method");
  const constructors = [
    () => env.__ks_v8_construct_s0(1),
    () => env.__ks_v8_construct_s1(1, 4, 1),
    () => env.__ks_v8_construct_s2(1, 0x44, 1, 2),
    () => env.__ks_v8_construct_s3(1, 0x444, 1, 2, 3),
  ];
  for (let n = 0; n < constructors.length; n++) {
    assert.ok(Number.isNaN(constructors[n]()));
    const result = env.__ks_host_take_val();
    assert.deepEqual(result.args, [1, 2, 3].slice(0, n));
    assert.equal(result.newTarget, Example);
  }
  assert.equal(env.__ks_v8_call_s4(3, 0x44440, 0, 1, 2, 3, 4), 4);
  assert.equal(env.__ks_v8_call_s5(3, 0x444440, 0, 1, 2, 3, 4, 5), 5);
  assert.equal(env.__ks_v8_call_method_s4(2, 1, 0x4444, 1, 2, 3, 4), 4);
  assert.equal(env.__ks_v8_call_method_s5(2, 1, 0x44444, 1, 2, 3, 4, 5), 5);
  const before = [calls, gets];
  for (const invoke of [
    () => env.__ks_v8_construct_s1(1, 12, 999),
    () => env.__ks_v8_construct_s2(1, 12 << 4, 1, 999),
    () => env.__ks_v8_construct_s3(1, 12 << 8, 1, 2, 999),
    () => env.__ks_v8_call_s4(3, 12 << 16, 0, 1, 2, 3, 999),
    () => env.__ks_v8_call_s5(3, 12, 999, 1, 2, 3, 4, 5),
    () => env.__ks_v8_call_method_s4(2, 1, 12 << 12, 1, 2, 3, 999),
    () => env.__ks_v8_call_method_s5(2, 1, 12 << 16, 1, 2, 3, 4, 999),
  ]) {
    assert.ok(Number.isNaN(invoke()));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 14, gen: 0, handle: 0x5a170001 });
  }
  assert.deepEqual([calls, gets], before);
});

test("the bridge maps expose four shared WeakMaps", () => {
  const { env } = loadBridgePreamble();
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
  const { env } = loadBridgePreamble();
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

test("fresh host objects are classified without repeating Proxy traps", () => {
  const { env, state } = loadBridgePreamble();
  const check = (value, payload) => {
    assert.ok(Number.isNaN(env.__ksPackHostRet(value)));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: payload });
    assert.equal(env.__ks_host_take_val(), value);
  };
  check({}, 0);
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([
    [Object.prototype, 0], [Promise.prototype, 1],
  ]));
  check(Object.prototype, 0);
  check(Promise.prototype, 0);
  check(Promise.resolve(), 1);
  check({}, 2);
  check([], 3);
  class Example {}
  env.__ks_v8_mirror_set(2, Example);
  assert.ok(Number.isNaN(env.__ks_v8_construct_s0(2)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 2 });
  assert.ok(env.__ks_host_take_val() instanceof Example);

  let traps = 0;
  const proxy = new Proxy({}, {
    getPrototypeOf() {
      traps++;
      env.__ksPackHostRet({ nested: true });
      return Object.prototype;
    },
  });
  check(proxy, 2);
  assert.equal(traps, 1);

  const promiseProxy = new Proxy({}, {
    getPrototypeOf() {
      traps++;
      return Promise.prototype;
    },
  });
  check(promiseProxy, 1);
  assert.equal(traps, 2);

  const cached = new Proxy({}, {
    getPrototypeOf() {
      env.__ksV8BoaCache.set(cached, 17);
      return Object.prototype;
    },
  });
  env.__ksPackHostRet(cached);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 17 });
  assert.equal(env.__ks_host_take_val(), cached);

  const error = new Error("getPrototypeOf");
  const throwing = new Proxy({}, {
    getPrototypeOf() {
      traps++;
      throw error;
    },
  });
  env.__ks_v8_mirror_set(1, { throwing });
  env.__ks_v8_key_set(1, "throwing");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 1)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), error);
  assert.equal(traps, 3);
});

test("fused host take survives a later setter without numeric setter exposure", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap());
  const value = {};
  const target = {};
  env.__ks_v8_mirror_set(1, target);
  env.__ks_v8_key_set(1, "x");
  env.__ksPackHostRet(value);
  let intercepted = false;
  let result;
  Object.defineProperty(Array.prototype, "0", {
    configurable: true,
    set() { intercepted = true; },
  });
  try {
    result = env.__ks_v8_take_and_pin(0, 2 * U32 + 5);
  } finally {
    delete Array.prototype[0];
  }
  assert.equal(env.__ks_v8_set_id(1, 1, 4, 7), 1);
  assert.equal(intercepted, false);
  assert.equal(result, value);
  assert.equal(target.x, 7);
  assert.equal(env.__ksV8Mirror[0], value);
  assert.equal(env.__ksV8BoaCache.get(value), 2 * U32 + 5);
  assert.equal(env.__ks_host_take_val(), undefined);
  env.__ksPackHostRet(value);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 2, handle: 2 * U32 + 5 });
  assert.equal(env.__ks_host_take_val(), value);
});

test("host return channel packs scalars, cached handles and values into meta", () => {
  const { env, state } = loadBridgePreamble();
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

  // Numbers cross directly without touching the pending meta words.
  writeMeta(state, HOST_META_IDX, 5, 0x1234);
  assert.equal(env.__ks_v8_get_id(0, 1), 4.5);
  assert.equal(env.__ks_v8_get_id(0, 2), Infinity);
  assert.equal(Object.is(env.__ks_v8_get_id(0, 3), -0), true);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0x1234 });
  assert.equal(env.__ks_host_take_val(), undefined);

  const scalar = (id, key, tag, value) => {
    const r = env.__ks_v8_get_id(0, id);
    assert.ok(Number.isNaN(r), key);
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag, gen: 0, handle: 0 }, key);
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
  env.__ks_v8_key_set(12, "obj");
  env.__ksV8BoaCache.set(obj, 42);
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 12)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 42 });
  assert.equal(env.__ks_host_take_val(), obj);
  assert.equal(env.__ks_host_take_val(), undefined);
  // A cached-handle hit keeps the value for the stale-handle fallback; the next fused op drops it.
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 12)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 42 });
  env.__ks_v8_get_id(0, 1);
  assert.equal(env.__ks_host_take_val(), undefined);

  // Generation-bearing 64-bit handles survive the two u32 meta words.
  const highHandle = 5 * U32 + 7;
  env.__ksV8BoaCache.set(obj, highHandle);
  assert.ok(Number.isNaN(env.__ks_v8_get_id(1, 12)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 5, handle: highHandle });
  assert.equal(env.__ks_host_take_val(), obj);

  const ours = {};
  env.__ksV8BoaCache.delete(obj);
  env.__ksOurV8.set(ours, 9);
  env.__ks_v8_mirror_set(2, { ours });
  env.__ks_v8_key_set(13, "ours");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(2, 13)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 11, gen: 0, handle: 9 });
  assert.equal(env.__ks_host_take_val(), undefined);

  const fn = () => 1;
  env.__ksV8FnHandles.set(fn, 11);
  env.__ks_v8_mirror_set(3, { fn });
  env.__ks_v8_key_set(14, "fn");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(3, 14)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 12, gen: 0, handle: 11 });
  assert.equal(env.__ks_host_take_val(), fn);
  assert.equal(env.__ks_host_take_val(), undefined);

  const fresh = () => 2;
  env.__ks_v8_mirror_set(4, { fresh });
  env.__ks_v8_key_set(15, "fresh");
  assert.ok(Number.isNaN(env.__ks_v8_get_id(4, 15)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 6, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), fresh);
});

test("fused get/set cross keys, indices and mirror slots", () => {
  const { env, state } = loadBridgePreamble();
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
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), "arr");
  assert.equal(env.__ks_v8_get_idx(1, 1), -2.25);
  const missing = env.__ks_v8_get_idx(0, 9);
  assert.ok(Number.isNaN(missing));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 0, gen: 0, handle: 0 });

  assert.equal(env.__ks_v8_set_idx(0, 1, 4, 250), 1);
  assert.equal(arr[1], 250);
  assert.equal(env.__ks_v8_set_id(0, 1, 4, 9), 1);
  assert.equal(arr.label, 9);
  env.__ks_v8_key_set(2, "u");
  assert.equal(env.__ks_v8_set_id(0, 2, 0, 0), 1);
  assert.equal(arr.u, undefined);
  assert.equal(env.__ks_v8_set_id(0, 2, 1, 0), 1);
  assert.equal(arr.u, null);
  assert.equal(env.__ks_v8_set_id(0, 2, 2, 0), 1);
  assert.equal(arr.u, false);
  assert.equal(env.__ks_v8_set_id(0, 2, 3, 0), 1);
  assert.equal(arr.u, true);

  const val = { byRef: 1 };
  env.__ks_v8_mirror_set(5, val);
  assert.equal(env.__ks_v8_set_id(0, 2, 13, 5), 1);
  assert.equal(arr.u, val);
  assert.equal(env.__ks_v8_set_idx_val(0, 2, "str"), 1);
  assert.equal(arr[2], "str");
  env.__ks_v8_key_set(3, "obj");
  assert.equal(env.__ks_v8_set_id_val(0, 3, val), 1);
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
  assert.equal(env.__ks_v8_set_id(slot, 4, 13, 7), 1);
  assert.equal(seen, original);
});

test("v8 index helpers coerce signed Wasm i32 indices to unsigned", () => {
  const { env } = loadBridgePreamble();
  const big = 0x80000000;
  const obj = { [String(big)]: 7 };
  env.__ks_v8_mirror_set(0, obj);
  const signed = big | 0;
  assert.equal(signed, -2147483648);
  assert.equal(env.__ks_v8_get_idx(0, signed), 7);
  assert.equal(env.__ks_v8_is_enum_idx(0, signed), 1);
  assert.equal(env.__ks_v8_set_idx(0, signed, 4, 99), 1);
  assert.equal(obj[String(big)], 99);
});

test("fused 0..3-arg calls pass this and arguments by tag", () => {
  const { env, state } = loadBridgePreamble();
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
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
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
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), "hi:recv");
});

test("fused bridge helpers stay re-entrant and ignore page patching", () => {
  const { env, state } = loadBridgePreamble();
  const inner = { kind: "inner" };
  const outer = { kind: "outer" };
  const nestedCalls = [];
  const pageState = {
    get outer() {
      const r = env.__ks_v8_get_id(1, 2);
      assert.ok(Number.isNaN(r));
      assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
      nestedCalls.push(env.__ks_host_take_val());
      env.__ks_v8_mirror_set(0, { outer: "mutated" });
      return outer;
    },
  };
  env.__ks_v8_mirror_set(0, pageState);
  env.__ks_v8_mirror_set(1, { inner });
  env.__ks_v8_key_set(1, "outer");
  env.__ks_v8_key_set(2, "inner");
  const outerResult = env.__ks_v8_get_id(0, 1);
  assert.ok(Number.isNaN(outerResult));
  assert.deepEqual(nestedCalls, [inner]);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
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
  let meta;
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
    meta = readMeta(state, HOST_META_IDX);
    val = env.__ks_host_take_val();
  } finally {
    Function.prototype.call = savedCall;
    Reflect.get = savedGet;
    Reflect.set = savedSet;
    WeakMap.prototype.get = savedWmGet;
  }
  assert.equal(got, 4);
  assert.equal(called, 10);
  assert.equal(setOk, 1);
  assert.equal(target.m, 7);
  assert.deepEqual(meta, { tag: 10, gen: 0, handle: 21 });
  assert.equal(val, cached);
});

test("v8-to-boa ret meta decodes tags, slots, proxy cache and throws", () => {
  const { env, state } = loadBridgePreamble();
  const expectTag = (tag, handle, expected) => {
    writeMeta(state, V8_META_IDX, tag, handle);
    const value = env.__ksV8Ret(Number.NaN);
    assert.equal(value, expected, `tag ${tag}`);
  };
  expectTag(0, 0, undefined);
  expectTag(1, 0, null);
  expectTag(2, 0, false);
  expectTag(3, 0, true);
  writeMeta(state, V8_META_IDX, 4, 0);
  assert.ok(Number.isNaN(env.__ksV8Ret(Number.NaN)));

  const slotValue = { slot: 3 };
  env.__ks_v8_mirror_set(3, slotValue);
  expectTag(5, 3, slotValue);

  const proxy = { boaProxy: true };
  const slot = 2 * U32 + 9;
  env.__ks_v8_boa_slot_set(slot, proxy);
  expectTag(6, slot, proxy);
  // Stale generation falls back to take_ret.
  const fallback = { fallback: true };
  state.fns.takeRet = () => fallback;
  expectTag(6, U32 + 9, fallback);
  expectTag(6, 7, fallback);

  const complex = { complex: true };
  writeMeta(state, V8_META_IDX, 7, 0);
  state.fns.takeRet = () => complex;
  assert.equal(env.__ksV8Ret(Number.NaN), complex);

  const error = new RangeError("meta throw");
  writeMeta(state, V8_META_IDX, 8, 0);
  state.fns.takeRet = () => error;
  assert.throws(() => env.__ksV8Ret(Number.NaN), (e) => e === error);
});

test("scratch return strings preserve exact UTF-16 code units", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  for (const [text, tag] of [
    ["", 0],
    ["a\0z", 10],
    ["café", 9],
    ["\ufeff😀", 9],
    ["a\ud800\0", 11],
    ["a".repeat(33), 10],
    ["😀".repeat(256), 9],
    ["\ud800".repeat(512), 11],
  ]) {
    const bytes = new Uint8Array(state.memory.buffer, state.stringOffset, text.length * 2);
    if (tag === 10) {
      for (let i = 0; i < text.length; i++) bytes[i] = text.charCodeAt(i);
    } else {
      const units = new Uint16Array(state.memory.buffer, state.stringOffset, text.length);
      for (let i = 0; i < text.length; i++) units[i] = text.charCodeAt(i);
    }
    writeMeta(state, V8_META_IDX, 13, (tag << 16) | text.length);
    assert.equal(env.__ksV8Ret(Number.NaN), text);
  }
  assert.equal(state.calls.filter((call) => call.name === "takeRet").length, 0);
});

test("scratch string leases cache decoded values without retaining a view", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const shell = targetForHandle(env, 23);
  internKeyId(env, "text");
  state.fns.shimGetId = () => {
    new Uint8Array(state.memory.buffer, state.stringOffset, 3).set([65, 0, 66]);
    setLeaseFlags(state, 1);
    writeMeta(state, V8_META_IDX, 13, (10 << 16) | 3);
    return Number.NaN;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), "A\0B");
  new Uint8Array(state.memory.buffer, state.stringOffset, 3).fill(0);
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), "A\0B");
  assert.equal(state.calls.filter((call) => call.name === "shimGetId").length, 1);
});

test("meta view refreshes after page JS grows memory in both directions", () => {
  const { env, state } = loadBridgePreamble();
  const oldMemory = state.memory;
  const newMemory = new Uint32Array(16);
  writeMeta({ memory: oldMemory }, HOST_META_IDX, 9, 123);
  const value = { afterGrow: true };
  env.__ks_v8_mirror_set(0, {
    get x() {
      state.memory = newMemory;
      return value;
    },
  });
  env.__ks_v8_key_set(1, "x");
  const r = env.__ks_v8_get_id(0, 1);
  assert.ok(Number.isNaN(r));
  // The write happened into the refreshed view, not the detached one.
  assert.deepEqual(readMeta({ memory: oldMemory }, HOST_META_IDX), {
    tag: 9,
    gen: 0,
    handle: 123,
  });
  assert.equal(state.memory, newMemory);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), value);

  const target = {};
  env.__ksTargetHandles.set(target, 4);
  const beforeGrowth = new Uint32Array(16);
  writeMeta({ memory: beforeGrowth }, HOST_META_IDX, 9, 456);
  state.memory = beforeGrowth;
  state.fns.shimGet = () => {
    const grown = new Uint32Array(16);
    writeMeta({ memory: grown }, V8_META_IDX, 3, 0);
    state.memory = grown;
    return Number.NaN;
  };
  assert.equal(env.__ksBridgeTrapGet(target, "key", undefined), true);
  assert.deepEqual(readMeta({ memory: beforeGrowth }, HOST_META_IDX), {
    tag: 9,
    gen: 0,
    handle: 456,
  });
  assert.deepEqual(readMeta(state, V8_META_IDX), { tag: 3, gen: 0, handle: 0 });
});

test("nested calls keep host and v8 meta pairs independent", () => {
  const { env, state } = loadBridgePreamble();
  const inner = { inner: true };
  const outer = { outer: true };
  env.__ks_v8_mirror_set(0, { a: inner });
  env.__ks_v8_mirror_set(1, {
    get a() {
      return inner;
    },
    get outer() {
      const r = env.__ks_v8_get_id(0, 1);
      assert.ok(Number.isNaN(r));
      assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
      assert.equal(env.__ks_host_take_val(), inner);
      writeMeta(state, V8_META_IDX, 3, 0);
      assert.equal(env.__ksV8Ret(Number.NaN), true);
      return outer;
    },
  });
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "outer");
  const r = env.__ks_v8_get_id(1, 2);
  assert.ok(Number.isNaN(r));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), outer);
  // V8->Boa meta pair still holds its independent tag.
  assert.deepEqual(readMeta(state, V8_META_IDX), { tag: 3, gen: 0, handle: 0 });

  // A V8->Boa trap stub that re-enters Boa writes only its own pair on return.
  const target = {};
  env.__ksTargetHandles.set(target, 9);
  state.fns.shimGet = () => {
    const nested = env.__ks_v8_get_id(0, 1);
    assert.ok(Number.isNaN(nested));
    assert.equal(env.__ks_host_take_val(), inner);
    writeMeta(state, V8_META_IDX, 1, 0);
    return Number.NaN;
  };
  assert.equal(env.__ksBridgeTrapGet(target, "key", undefined), null);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });

  // An outer V8 call writes its host meta only after the nested call completes.
  env.__ks_v8_mirror_set(2, () => {
    writeMeta(state, V8_META_IDX, 2, 0);
    assert.equal(env.__ksV8Ret(Number.NaN), false);
    return "outer-value";
  });
  const r2 = env.__ks_v8_call0(2, 0, 0, undefined);
  assert.ok(Number.isNaN(r2));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val(), "outer-value");
  assert.deepEqual(readMeta(state, V8_META_IDX), { tag: 2, gen: 0, handle: 0 });
});

test("v8-to-boa arg classification uses scalar handles for known objects", () => {
  const { env, state } = loadBridgePreamble();
  const [callDispatch, , methodDispatch] = env.__ks_bridge_tramp_shims();
  const boaProxy = { boa: 1 };
  const weakObj = { weak: 1 };
  const hostFn = () => 1;
  env.__ksOurV8.set(boaProxy, 42);
  env.__ksV8BoaCache.set(weakObj, 2 * U32 + 5);
  env.__ksV8FnHandles.set(hostFn, 77);

  state.calls.length = 0;
  assert.equal(callDispatch.c1(7, undefined, boaProxy), 0);
  let call = state.calls.at(-1);
  assert.equal(call.name, "callS1");
  assert.equal(call.args[0], 7);
  assert.equal(call.args[1] & 0xf, 0);
  assert.equal((call.args[1] >> 4) & 0xf, 10);
  assert.equal(call.args[2], 0);
  assert.equal(call.args[3], 42, "Boa handle rides in a0_num");
  assert.equal(call.args.length, 4, "scalar call passes no JsValue slots");

  state.calls.length = 0;
  assert.equal(methodDispatch.m0(8, 9, boaProxy), 0);
  call = state.calls.at(-1);
  assert.equal(call.name, "methodS0");
  assert.equal(call.args[2], 10);
  assert.equal(call.args[3], 42);
  assert.equal(call.args.length, 4, "scalar method passes no JsValue slots");

  // Scalar 0-arg call routes to the scalar export with no JsValue slots.
  state.calls.length = 0;
  assert.equal(callDispatch.c0(6, 7.5), 0);
  call = state.calls.at(-1);
  assert.equal(call.name, "callS0");
  assert.deepEqual(call.args, [6, 4, 7.5]);

  state.calls.length = 0;
  assert.equal(callDispatch.c2(1, weakObj, "x", hostFn), 0);
  call = state.calls.at(-1);
  let tags = call.args[1];
  assert.equal(tags & 0xf, 11);
  assert.equal((tags >> 4) & 0xf, 5);
  assert.equal((tags >> 8) & 0xf, 12);
  assert.equal(call.args[2], 2 * U32 + 5);
  assert.equal(call.args[3], weakObj);
  assert.equal(call.args[4], 0);
  assert.equal(call.args[5], "x");
  assert.equal(call.args[6], 77);
  assert.equal(call.args[7], hostFn);

  state.calls.length = 0;
  assert.equal(callDispatch.c3(1, undefined, boaProxy, hostFn, weakObj), 0);
  call = state.calls.at(-1);
  assert.equal(call.name, "callS3");
  tags = call.args[1];
  assert.equal(tags & 0xf, 0);
  assert.equal((tags >> 4) & 0xf, 10);
  assert.equal((tags >> 8) & 0xf, 12);
  assert.equal((tags >> 12) & 0xf, 11);
  assert.equal(call.args[2], 0);
  assert.equal(call.args[3], 42);
  assert.equal(call.args[4], 77);
  assert.equal(call.args[5], 2 * U32 + 5);
  assert.equal(call.args.length, 6, "scalar call3 passes no JsValue slots");

  // Trap set classifies a Boa proxy value as tag 10 with its handle in val_num.
  const target = {};
  env.__ksTargetHandles.set(target, 3);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(target, "k", boaProxy, undefined), true);
  call = state.calls.at(-1);
  assert.equal(call.name, "shimSet");
  assert.equal(call.args[2] >> 4, 10);
  assert.equal(call.args[3], 42);
});

test("bounded string intern ids cross both directions", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_v8_mirror_set(0, { str: "item" });
  env.__ks_v8_key_set(1, "str");
  env.__ks_v8_str_set(7, "item");

  const r = env.__ks_v8_get_id(0, 1);
  assert.ok(Number.isNaN(r));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 13, gen: 0, handle: 7 });

  writeMeta(state, V8_META_IDX, 9, 7);
  assert.equal(env.__ksV8Ret(Number.NaN), "item");

  const echo = (a) => a;
  env.__ks_v8_mirror_set(1, echo);
  const echoResult = env.__ks_v8_call1(1, 0 | (15 << 4), 0, undefined, 7, undefined);
  assert.ok(Number.isNaN(echoResult));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 13, gen: 0, handle: 7 });

  env.__ks_v8_mirror_set(2, {});
  env.__ks_v8_key_set(2, "s");
  assert.equal(env.__ks_v8_set_id(2, 2, 15, 7), 1);
  assert.equal(env.__ksV8Mirror[2].s, "item");

  const target = {};
  env.__ksTargetHandles.set(target, 3);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(target, "k", "item", undefined), true);
  const call = state.calls.at(-1);
  assert.equal(call.name, "shimSet");
  assert.equal(call.args[2] >> 4, 13);
  assert.equal(call.args[3], 7);
  assert.equal(call.args[4], undefined);
  assert.equal(env.__ksBridgeTrapSet(target, "k", "item", undefined), true);
  const call2 = state.calls.at(-1);
  assert.equal(call2.name, "setIdStrId");
  assert.equal(call2.args[2], 7);
});

test("fused method call helpers get then call with the object as this", () => {
  const { env, state } = loadBridgePreamble();
  const order = [];
  const receiver = {
    base: 10,
    get m() {
      order.push("get");
      return function (a, b, c) {
        order.push("call");
        if (typeof a === "string") return a;
        return this.base + (a || 0) + (b || 0) + (c || 0);
      };
    },
  };
  env.__ks_v8_mirror_set(0, receiver);
  env.__ks_v8_key_set(1, "m");
  env.__ks_v8_str_set(7, "item");

  assert.equal(env.__ks_v8_call_method0(0, 1), 10);
  assert.deepEqual(order, ["get", "call"]);
  assert.equal(
    env.__ks_v8_call_method2(0, 1, 4, 2, undefined, 4, 3, undefined),
    15,
  );
  const strResult = env.__ks_v8_call_method1(0, 1, 15, 7, undefined);
  assert.ok(Number.isNaN(strResult));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 13, gen: 0, handle: 7 });

  env.__ks_v8_mirror_set(1, { num: 5 });
  env.__ks_v8_key_set(2, "num");
  const missing = env.__ks_v8_call_method0(1, 2);
  assert.ok(Number.isNaN(missing));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 14, gen: 0, handle: 0 });
});

test("batched enumerable own keys write packed key ids in trap order", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_v8_key_set(3, "alpha");
  env.__ks_v8_key_set(4, "beta");
  env.__ks_v8_key_set(5, "hidden");
  const obj = { alpha: 1, hidden: 2, beta: 3 };
  Object.defineProperty(obj, "hidden", { enumerable: false });
  obj[Symbol("s")] = 4;

  const keysIdx = state.keysOffset >>> 2;
  assert.equal(env.__ks_v8_own_enum_keys_buf(obj), 1);
  assert.equal(state.memory[keysIdx], 2);
  assert.deepEqual([...state.memory.slice(keysIdx + 1, keysIdx + 3)], [3, 4]);

  const trapOrder = [];
  const proxy = new Proxy(obj, {
    ownKeys(target) {
      trapOrder.push("ownKeys");
      return ["beta", "alpha", "hidden"];
    },
    getOwnPropertyDescriptor(target, key) {
      trapOrder.push(`gopd:${key}`);
      return Reflect.getOwnPropertyDescriptor(target, key);
    },
  });
  assert.equal(env.__ks_v8_own_enum_keys_buf(proxy), 1);
  assert.equal(state.memory[keysIdx], 2);
  assert.deepEqual([...state.memory.slice(keysIdx + 1, keysIdx + 3)], [4, 3]);
  assert.deepEqual(trapOrder, [
    "ownKeys",
    "gopd:beta",
    "gopd:alpha",
    "gopd:hidden",
  ]);

  assert.equal(env.__ks_v8_own_enum_keys_buf({ unknown: 1 }), 0);
});

test("private arrays and captured intrinsics resist page patching", () => {
  const { env, state } = loadBridgePreamble();
  const proxy = { proxy: true };
  const slot = 9;
  env.__ks_v8_boa_slot_set(slot, proxy);
  env.__ksV8Mirror[3] = { mirror: true };
  env.__ksBoaKeys[2] = "key";

  let intercepted = false;
  const savedMapGet = Map.prototype.get;
  const savedMapSet = Map.prototype.set;
  const savedWeakRefDeref = WeakRef.prototype.deref;
  const savedReflectDefine = Reflect.defineProperty;
  try {
    Object.defineProperty(Array.prototype, "4", {
      configurable: true,
      set() {
        intercepted = true;
      },
    });
    Object.defineProperty(Array.prototype, "9", {
      configurable: true,
      set() {
        intercepted = true;
      },
    });
    Map.prototype.get = () => {
      throw new Error("patched map get");
    };
    Map.prototype.set = () => {
      throw new Error("patched map set");
    };
    WeakRef.prototype.deref = () => {
      throw new Error("patched weakref deref");
    };
    Reflect.defineProperty = () => {
      throw new Error("patched defineProperty");
    };
    writeMeta(state, V8_META_IDX, 6, slot);
    assert.equal(env.__ksV8Ret(Number.NaN), proxy);
    env.__ks_v8_boa_slot_set(10, proxy);
    env.__ks_v8_mirror_set(4, { afterPatch: true });
    env.__ks_v8_key_set(9, "after");
    assert.equal(env.__ksV8Mirror[4].afterPatch, true);
    assert.equal(env.__ksBoaKeys[9], "after");
    assert.equal(env.__ks_v8_is_enum_id(3, 2), -1);
    assert.equal(env.__ks_v8_gopd_pack_id(3, 2), null);
  } finally {
    delete Array.prototype[4];
    delete Array.prototype[9];
    Map.prototype.get = savedMapGet;
    Map.prototype.set = savedMapSet;
    WeakRef.prototype.deref = savedWeakRefDeref;
    Reflect.defineProperty = savedReflectDefine;
  }
  assert.equal(intercepted, false);

  // Enum and descriptor helpers use key ids without a string argument crossing.
  env.__ks_v8_mirror_set(5, { a: 1 });
  env.__ksBoaKeys[10] = "a";
  assert.equal(env.__ks_v8_is_enum_id(5, 10), 1);
  assert.equal(env.__ks_v8_is_enum_idx(5, 0), -1);
  env.__ksBoaKeys[11] = "missing";
  assert.equal(env.__ks_v8_is_enum_id(5, 11), -1);
  assert.deepEqual(env.__ks_v8_gopd_pack_id(5, 10), [1, 1]);
  env.__ks_v8_mirror_set(7, [10, 20]);
  assert.equal(env.__ks_v8_is_enum_idx(7, 0), 1);
  assert.deepEqual(env.__ks_v8_gopd_pack_idx(7, 0), [1, 10]);
  env.__ks_v8_mirror_set(6, { a: 1, b: 2 });
  assert.equal(env.__ks_v8_own_keys_str_slot(6), "\u0001a\u0000b");
});

test("for-in keys snapshot skips symbols, non-enumerables and custom prototypes", () => {
  const { env } = loadBridgePreamble();
  const sym = Symbol("ignored");
  const obj = { a: 1, second: 2 };
  Object.defineProperty(obj, "hidden", { value: 3, enumerable: false });
  obj[sym] = 4;
  env.__ks_v8_mirror_set(0, obj);
  assert.equal(env.__ks_v8_for_in_keys(0), "\u0002a\u0000second");

  const nulKey = {};
  nulKey["a\u0000b"] = 1;
  env.__ks_v8_mirror_set(1, nulKey);
  assert.equal(env.__ks_v8_for_in_keys(1), null);

  const emptyKey = { "": 1 };
  env.__ks_v8_mirror_set(6, emptyKey);
  assert.equal(env.__ks_v8_for_in_keys(6), null);

  const empty = {};
  env.__ks_v8_mirror_set(7, empty);
  assert.equal(env.__ks_v8_for_in_keys(7), "\u0002");

  const bare = Object.create(null);
  bare.x = 1;
  env.__ks_v8_mirror_set(2, bare);
  assert.equal(env.__ks_v8_for_in_keys(2), "\u0001x");

  const base = { inherited: 1 };
  const child = Object.create(base);
  child.own = 2;
  env.__ks_v8_mirror_set(3, child);
  assert.equal(env.__ks_v8_for_in_keys(3), null);

  const patchedGopd = Reflect.getOwnPropertyDescriptor;
  const patchedProto = Reflect.getPrototypeOf;
  try {
    Reflect.getOwnPropertyDescriptor = () => {
      throw new Error("patched gopd");
    };
    Reflect.getPrototypeOf = () => {
      throw new Error("patched getPrototypeOf");
    };
    env.__ks_v8_mirror_set(4, { patched: 1 });
    assert.equal(env.__ks_v8_for_in_keys(4), "\u0002patched");
  } finally {
    Reflect.getOwnPropertyDescriptor = patchedGopd;
    Reflect.getPrototypeOf = patchedProto;
  }

  Object.defineProperty(Object.prototype, "polluted", {
    value: 1,
    enumerable: true,
    configurable: true,
  });
  try {
    env.__ks_v8_mirror_set(5, { clean: 1 });
    assert.equal(env.__ks_v8_for_in_keys(5), null);
  } finally {
    delete Object.prototype.polluted;
  }
});

test("indexed get and Float32Array set use direct property access", () => {
  const { env, state } = loadBridgePreamble();
  const f32 = new Float32Array([1.5, -2.25, 3.5]);
  env.__ks_v8_mirror_set(0, f32);
  env.__ks_v8_key_set(1, "0");

  const patchedGet = Reflect.get;
  let got;
  let gotKey;
  let gotId;
  try {
    Reflect.get = () => {
      throw new Error("patched get");
    };
    got = env.__ks_v8_get_idx(0, 1);
    gotKey = env.__ks_v8_get_idx(0, 2);
    gotId = env.__ks_v8_get_id(0, 1);
  } finally {
    Reflect.get = patchedGet;
  }
  assert.equal(got, -2.25);
  assert.equal(gotKey, 3.5);
  assert.equal(gotId, 1.5);

  assert.equal(env.__ks_v8_set_idx(0, 1, 4, 2.5), 1);
  assert.equal(f32[1], 2.5);

  // A Proxy around a view is not a view itself; its set trap must still run.
  let trapped;
  const proxy = new Proxy(f32, {
    set(target, key, value) {
      trapped = [key, value];
      target[key] = value;
      return true;
    },
  });
  env.__ks_v8_mirror_set(1, proxy);
  assert.equal(env.__ks_v8_set_idx(1, 0, 4, 7.5), 1);
  assert.deepEqual(trapped, ["0", 7.5]);
  assert.equal(f32[0], 7.5);

  // A detached view falls through to Reflect.set without throwing.
  const buffer = new ArrayBuffer(8);
  const detached = new Float32Array(buffer);
  env.__ks_v8_mirror_set(2, detached);
  structuredClone(buffer, { transfer: [buffer] });
  assert.equal(env.__ks_v8_set_idx(2, 0, 4, 1), 1);

  if (typeof BigInt64Array === "function") {
    const big = new BigInt64Array(2);
    env.__ks_v8_mirror_set(3, big);
    assert.equal(env.__ks_v8_set_idx(3, 0, 4, 1.5), 2);
    assert.ok(env.__ks_host_take_val() instanceof TypeError);
  }
});

test("page-script wrappers keep zero formal parameters", () => {
  const globals = readFileSync(
    new URL("../packages/page-script/src/globals.ts", import.meta.url),
    "utf8",
  );
  const cases = readFileSync(new URL("./hotpath/bridge-cases.mjs", import.meta.url), "utf8");
  const globalsSlice = globals.slice(
    globals.indexOf("if (!ksInternals.wrapBoaFunction)"),
    globals.indexOf("if (!ksInternals.bridgeHelper)"),
  );
  const casesSlice = cases.slice(
    cases.indexOf("if (!rec.wrapBoaFunction)"),
    cases.indexOf("if (!rec.bridgeHelper)"),
  );
  for (const [label, slice] of [
    ["page-script", globalsSlice],
    ["bridge-cases", casesSlice],
  ]) {
    assert.ok(slice.length > 0, `${label}: wrapper slice located`);
    const returns = slice.match(/return function \([^)]*\)/g) ?? [];
    assert.ok(returns.length >= 4, `${label}: both wrappers return inner functions`);
    for (const sig of returns) {
      assert.match(
        sig,
        /^return function \((?:|this: unknown)\)$/,
        `${label}: wrapper takes no formal parameters: ${sig}`,
      );
    }
  }
});

test("page-script constructor wrapper uses scalar dispatch and falls back for longer calls", () => {
  const globals = readFileSync(
    new URL("../packages/page-script/src/globals.ts", import.meta.url),
    "utf8",
  );
  const source = globals.slice(
    globals.indexOf("if (!ksInternals.wrapBoaFunction)"),
    globals.indexOf("if (!ksInternals.wrapBoaMethod)"),
  );
  const ksInternals = {};
  const install = new Function("ksInternals", "arraySlice", stripTypeScriptTypes(source));
  install(ksInternals, Array.prototype.slice);
  const seen = [];
  const call = Object.assign(() => "fallback call", { c0: () => "scalar call" });
  const ctor = Object.assign(
    (handle, args) => ({ handle, args, fallback: true }),
    ...Array.from({ length: 4 }, (_, n) => ({
      [`c${n}`]: (handle, ...args) => {
        seen.push([handle, ...args]);
        return { handle, args };
      },
    })),
  );
  const Wrapped = ksInternals.wrapBoaFunction(call, ctor, 42);
  assert.equal(Wrapped.length, 0);
  assert.equal(Wrapped(), "scalar call");
  assert.deepEqual(new Wrapped(), { handle: 42, args: [] });
  assert.deepEqual(new Wrapped(1), { handle: 42, args: [1] });
  assert.deepEqual(new Wrapped(1, 2), { handle: 42, args: [1, 2] });
  assert.deepEqual(new Wrapped(1, 2, 3), { handle: 42, args: [1, 2, 3] });
  assert.deepEqual(seen, [[42], [42, 1], [42, 1, 2], [42, 1, 2, 3]]);
  assert.deepEqual(new Wrapped(1, 2, 3, 4), {
    handle: 42,
    args: [1, 2, 3, 4],
    fallback: true,
  });
  const Legacy = ksInternals.wrapBoaFunction(call, (handle, args) => ({ handle, args }), 7);
  assert.deepEqual(new Legacy(9), { handle: 7, args: [9] });
  assert.equal(Legacy(1, 2, 3, 4), "fallback call");
  const longCall = Object.assign(() => "fallback", {
    c0: () => 0,
    c4: (_handle, _receiver, ...args) => args,
    c5: (_handle, _receiver, ...args) => args,
  });
  const Long = ksInternals.wrapBoaFunction(longCall, ctor, 8);
  assert.deepEqual(Long(1, 2, 3, 4), [1, 2, 3, 4]);
  assert.deepEqual(Long(1, 2, 3, 4, 5), [1, 2, 3, 4, 5]);
});

test("bridge-cases constructor wrapper matches page-script dispatch and falls back", () => {
  const cases = readFileSync(new URL("./hotpath/bridge-cases.mjs", import.meta.url), "utf8");
  const source = cases.slice(
    cases.indexOf("if (!rec.wrapBoaFunction)"),
    cases.indexOf("if (!rec.wrapBoaMethod)"),
  );
  const rec = {};
  new Function("rec", source)(rec);
  const seen = [];
  const ctor = Object.assign(
    (handle, args) => ({ handle, args, fallback: true }),
    ...Array.from({ length: 4 }, (_, n) => ({
      [`c${n}`]: (handle, ...args) => {
        seen.push([handle, ...args]);
        return { handle, args };
      },
    })),
  );
  const call = Object.assign((handle, thisArg, args) => ({ handle, args, fallback: true }), {
    c0: () => "c0",
    c1: (_handle, _thisArg, a) => a,
    c2: (_handle, _thisArg, a, b) => a + b,
    c3: (_handle, _thisArg, a, b, c) => a + b + c,
    c4: (_handle, _thisArg, ...args) => args,
    c5: (_handle, _thisArg, ...args) => args,
  });
  const Wrapped = rec.wrapBoaFunction(call, ctor, 42);
  assert.equal(Wrapped.length, 0);
  assert.equal(Wrapped(), "c0");
  assert.deepEqual(new Wrapped(), { handle: 42, args: [] });
  assert.deepEqual(new Wrapped(1), { handle: 42, args: [1] });
  assert.deepEqual(new Wrapped(1, 2), { handle: 42, args: [1, 2] });
  assert.deepEqual(new Wrapped(1, 2, 3), { handle: 42, args: [1, 2, 3] });
  assert.deepEqual(seen, [[42], [42, 1], [42, 1, 2], [42, 1, 2, 3]]);
  assert.deepEqual(new Wrapped(1, 2, 3, 4), {
    handle: 42,
    args: [1, 2, 3, 4],
    fallback: true,
  });
  assert.deepEqual(Wrapped(1, 2, 3, 4), [1, 2, 3, 4]);
  assert.deepEqual(Wrapped(1, 2, 3, 4, 5), [1, 2, 3, 4, 5]);
  const noScalarLong = Object.assign((handle, thisArg, args) => ({ handle, args }), {
    c0: () => 0,
    c1: () => 0,
    c2: () => 0,
    c3: () => 0,
  });
  const Short = rec.wrapBoaFunction(noScalarLong, (handle, args) => ({ handle, args }), 7);
  assert.deepEqual(Short(9, 8, 7, 6), { handle: 7, args: [9, 8, 7, 6] });
  const Legacy = rec.wrapBoaFunction(call, (handle, args) => ({ handle, args }), 7);
  assert.equal(Legacy(), "c0");
  assert.deepEqual(new Legacy(9), { handle: 7, args: [9] });
});

test("hot Boa-to-V8 imports avoid catch wrappers and use scalar call variants", () => {
  const bridge = readFileSync(
    new URL("../packages/core/src/js/boa_bridge.rs", import.meta.url),
    "utf8",
  );
  const start = bridge.indexOf("fn __ks_bridge_tramp_shims");
  const end = bridge.indexOf("fn host_throw_stashed");
  assert.ok(start > 0 && end > start, "extern bridge block located");
  const block = bridge.slice(start, end);
  const hot = [
    "__ks_v8_get_id",
    "__ks_v8_get_idx",
    "__ks_v8_set_id",
    "__ks_v8_set_idx",
    "__ks_v8_set_id_val",
    "__ks_v8_set_idx_val",
    "__ks_v8_call0",
    "__ks_v8_call1",
    "__ks_v8_call2",
    "__ks_v8_call3",
    "__ks_v8_call_s0",
    "__ks_v8_call_s1",
    "__ks_v8_call_s2",
    "__ks_v8_call_s3",
    "__ks_v8_is_enum_id",
    "__ks_v8_is_enum_idx",
    "__ks_v8_gopd_pack_id",
    "__ks_v8_gopd_pack_idx",
  ];
  for (const name of hot) {
    const decl = new RegExp(`((?:#[^\\n]*\\n\\s*)*)fn ${name}\\(([^;]*?)\\) -> ([^;]+);`);
    const match = decl.exec(block);
    assert.ok(match, `${name} declared`);
    assert.ok(!match[1].includes("catch"), `${name} is not a wasm-bindgen catch import`);
    assert.ok(!match[3].includes("Result<"), `${name} returns a plain scalar`);
  }
  for (const name of [
    "__ks_v8_call_s0",
    "__ks_v8_call_s1",
    "__ks_v8_call_s2",
    "__ks_v8_call_s3",
  ]) {
    const match = new RegExp(`fn ${name}\\(([^;]*?)\\) -> f64;`).exec(block);
    assert.ok(match, `${name} declared`);
    assert.ok(!match[1].includes("JsValue"), `${name} takes no JsValue argument`);
  }

  const exports = readFileSync(
    new URL("../packages/core/src/js/exports.rs", import.meta.url),
    "utf8",
  );
  const scalarExports = [
    "ks_bridge_shim_get_id",
    "ks_bridge_shim_set_id",
    "ks_bridge_call_s0",
    "ks_bridge_call_s1",
    "ks_bridge_call_s2",
    "ks_bridge_call_s3",
    "ks_bridge_method_s0",
    "ks_bridge_method_s1",
    "ks_bridge_method_s2",
    "ks_bridge_method_s3",
  ];
  for (const name of scalarExports) {
    const decl = new RegExp(`pub fn ${name}\\(([^;]*?)\\)\\s*->\\s*([^\\s{]+)\\s*\\{`);
    const match = decl.exec(exports);
    assert.ok(match, `${name} exported`);
    assert.ok(!match[1].includes("JsValue"), `${name} takes no JsValue argument`);
    assert.match(match[2], /^(f64|u32)$/, `${name} returns a plain scalar`);
  }

  const build = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  const preambleStart = build.indexOf("const preamble = `// BRIDGE-TRAMP-MARKER-v1");
  const preambleEnd = build.indexOf("`;", preambleStart);
  const preamble = build.slice(preambleStart, preambleEnd);
  for (const needle of [
    "ks_bridge_shim_get_id(",
    "ks_bridge_shim_set_id(",
    "ks_bridge_call_s0(",
    "ks_bridge_call_s1(",
    "ks_bridge_call_s2(",
    "ks_bridge_call_s3(",
    "ks_bridge_method_s0(",
    "ks_bridge_method_s1(",
    "ks_bridge_method_s2(",
    "ks_bridge_method_s3(",
  ]) {
    assert.ok(preamble.includes(needle), `preamble calls ${needle}`);
  }
  assert.ok(preamble.includes("function __ksThrowRet("), "preamble has inline throw signalling");
});

test("hot getters, setters and scalar calls signal throws via host meta", () => {
  const { env, state } = loadBridgePreamble();
  const holder = {
    set boom(v) {
      throw new Error("setter boom");
    },
    get bad() {
      throw new Error("getter boom");
    },
    set ok(v) {
      this.okValue = v;
    },
  };
  env.__ks_v8_mirror_set(0, holder);
  env.__ks_v8_key_set(1, "boom");
  env.__ks_v8_key_set(2, "bad");
  env.__ks_v8_key_set(3, "ok");

  assert.equal(env.__ks_v8_set_id(0, 1, 4, 5), 2);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
  let err = env.__ks_host_take_val();
  assert.ok(err instanceof Error);
  assert.equal(err.message, "setter boom");
  assert.equal(env.__ks_host_take_val(), undefined);

  assert.equal(env.__ks_v8_set_id_val(0, 1, { v: 1 }), 2);
  err = env.__ks_host_take_val();
  assert.equal(err.message, "setter boom");

  assert.equal(env.__ks_v8_set_id(0, 3, 4, 11), 1);
  assert.equal(holder.okValue, 11);

  const frozen = Object.freeze({ x: 1 });
  env.__ks_v8_mirror_set(1, frozen);
  env.__ks_v8_key_set(4, "x");
  assert.equal(env.__ks_v8_set_id(1, 4, 4, 2), 0);
  assert.equal(env.__ks_v8_set_idx(1, 0, 4, 2), 0);

  const idxHolder = {};
  Object.defineProperty(idxHolder, "0", {
    set() {
      throw new Error("idx setter");
    },
    get() {
      throw new Error("idx getter");
    },
  });
  env.__ks_v8_mirror_set(2, idxHolder);
  assert.equal(env.__ks_v8_set_idx(2, 0, 4, 2), 2);
  assert.equal(env.__ks_host_take_val().message, "idx setter");
  assert.ok(Number.isNaN(env.__ks_v8_get_idx(2, 0)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val().message, "idx getter");

  assert.ok(Number.isNaN(env.__ks_v8_get_id(0, 2)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val().message, "getter boom");

  // Scalar call variants pass this/args by tag and decode throws from meta.
  const recv = { base: 100 };
  env.__ks_v8_mirror_set(3, function (a, b) {
    return this.base + a + b;
  });
  env.__ks_v8_mirror_set(4, recv);
  const tags = 13 | (4 << 4) | (4 << 8);
  assert.equal(env.__ks_v8_call_s2(3, tags, 4, 1, 2), 103);

  let calls = [];
  env.__ks_v8_mirror_set(5, function (a) {
    calls.push([this && this.mark, a]);
    return a * 2;
  });
  env.__ks_v8_mirror_set(6, { mark: "m" });
  assert.equal(env.__ks_v8_call_s1(5, 13 | (4 << 4), 6, 7), 14);
  assert.deepEqual(calls, [["m", 7]]);

  env.__ks_v8_mirror_set(7, () => {
    throw new Error("call boom");
  });
  const thrown = env.__ks_v8_call_s0(7, 0, 0);
  assert.ok(Number.isNaN(thrown));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
  assert.equal(env.__ks_host_take_val().message, "call boom");
});

test("proxy traps route cached non-inherited keys to pure-scalar exports", () => {
  const { env, state } = loadBridgePreamble();
  const shell = {};
  const recv = {};
  const inheritedRecv = {};
  env.__ksTargetHandles.set(shell, 7);
  env.__ksOurV8.set(recv, 7);

  // First key touch interns through the JsValue path; cached keys take the scalar path.
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 0);
  let call = state.calls.at(-1);
  assert.equal(call.name, "shimGet");
  const keyId = call.args[1];
  assert.ok(keyId > 0);

  state.fns.shimGetId = () => 3.5;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 3.5);
  call = state.calls.at(-1);
  assert.equal(call.name, "shimGetId");
  assert.deepEqual(call.args, [7, keyId]);

  // Inherited receivers and uncached keys/symbols stay on the full path.
  state.calls.length = 0;
  env.__ksBridgeTrapGet(shell, "prop", inheritedRecv);
  assert.equal(state.calls.at(-1).name, "shimGet");

  state.calls.length = 0;
  env.__ksBridgeTrapGet(shell, Symbol("s"), recv);
  assert.equal(state.calls.at(-1).name, "shimGet");

  // Set: first touch interns, cached scalar value uses the scalar setter.
  state.fns.shimSet = () => true;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "setProp", 9, recv), true);
  call = state.calls.at(-1);
  assert.equal(call.name, "shimSet");
  const setKeyId = call.args[1];
  assert.ok(setKeyId > 0);

  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "setProp", 10, recv), true);
  call = state.calls.at(-1);
  assert.equal(call.name, "shimSetId");
  assert.deepEqual(call.args, [7, setKeyId, 4, 10]);

  // A scalar setter throw (2) propagates the stashed V8 exception.
  const thrown = new Error("set threw");
  state.fns.shimSetId = () => 2;
  state.fns.takeRet = () => thrown;
  assert.throws(
    () => env.__ksBridgeTrapSet(shell, "setProp", 1, recv),
    (e) => e === thrown,
  );

  // String and complex values keep the JsValue path.
  state.fns.shimSet = () => true;
  state.fns.shimSetId = () => 1;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "setProp", "text", recv), true);
  assert.equal(state.calls.at(-1).name, "shimSet");
});

function internKeyId(env, key) {
  return env.__ksInternKey(key) & 0x7fffffff;
}

function targetForHandle(env, handle) {
  const shell = {};
  env.__ksTargetHandles.set(shell, handle);
  return shell;
}

test("v8-to-boa lease serves repeated reads without crossing", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 7;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "prop");
  let calls = 0;
  state.fns.shimGetId = () => {
    calls += 1;
    setLeaseFlags(state, 1);
    return 4.5;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", undefined), 4.5);
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", undefined), 4.5);
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", undefined), 4.5);
  assert.equal(calls, 1);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimGetId"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId]);
  const lease = env.__ksBoaLease.get(handle);
  assert.ok(lease);
  assert.equal(lease.flags[keyId], 1);
  assert.equal(lease.vals[keyId], 4.5);
});

test("v8-to-boa lease caches short string reads through take_ret", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 8;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "label");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    writeMeta(state, V8_META_IDX, 7, 0);
    return Number.NaN;
  };
  state.fns.takeRet = () => "node";
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "label", undefined), "node");
  assert.equal(env.__ksBridgeTrapGet(shell, "label", undefined), "node");
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
  assert.equal(state.calls.filter((c) => c.name === "takeRet").length, 1);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.flags[keyId], 1);
  assert.equal(lease.vals[keyId], "node");
});

test("descriptor leases accept 512 UTF-16 units but not longer strings", () => {
  for (const value of ["a".repeat(512), "😀".repeat(256), "a".repeat(513)]) {
    const { env, state } = loadBridgePreamble();
    const shell = targetForHandle(env, 8);
    const keyId = internKeyId(env, "label");
    state.fns.shimGopd = () => ({
      value, configurable: true, enumerable: true, writable: true,
    });
    assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "label").value, value);
    assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "label").value, value);
    const calls = state.calls.filter((call) => call.name === "shimGopd").length;
    assert.equal(calls, value.length <= 512 ? 1 : 2);
    if (value.length <= 512) assert.equal(env.__ksBoaLease.get(8).vals[keyId], value);
  }
});

test("V8 property leases accept 512 code units and reject 513", () => {
  const { env, state } = loadBridgePreamble();
  const strings = ["a".repeat(512), "😀".repeat(256), "a".repeat(513)];
  for (let i = 0; i < strings.length; i++) {
    env.__ks_v8_mirror_set(i, { value: strings[i] });
    env.__ks_v8_key_set(i + 1, "value");
    env.__ks_v8_get_id_lease(i, i + 1, 1);
    assert.equal(state.memory[LEASE_FLAGS_IDX] & 1, i < 2 ? 1 : 0);
    assert.equal(env.__ks_host_take_val(), strings[i]);
  }
});

test("v8-to-boa lease defers scalar writes and flushes before Boa entries", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 11;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "count");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  const armLease = () => {
    assert.equal(env.__ksBridgeTrapGet(shell, "count", undefined), 1);
    assert.equal(env.__ksBoaLease.get(handle).flags[keyId], 5);
    state.calls.length = 0;
  };
  armLease();
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 5, undefined), true);
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 6, undefined), true);
  assert.equal(state.calls.length, 0);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
  assert.equal(env.__ksDirtyLeases.size, 1);
  state.fns.shimSetId = () => 1;
  state.fns.shimHas = () => false;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapHas(shell, "count"), false);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId", "shimHas"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 6]);
  assert.equal(state.memory[LEASE_STATE_IDX], 0);
  assert.equal(env.__ksDirtyLeases.size, 0);

  armLease();
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 7, undefined), true);
  const [callDispatch, , methodDispatch] = env.__ks_bridge_tramp_shims();
  state.fns.callS0 = () => 9;
  state.fns.methodS0 = () => 4;
  state.calls.length = 0;
  assert.equal(callDispatch.c0(handle, undefined), 9);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId", "callS0"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 7]);
  assert.equal(env.__ksDirtyLeases.size, 0);

  armLease();
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 8, undefined), true);
  state.calls.length = 0;
  env.__ks_boa_lease_flush();
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 8]);
  assert.equal(state.memory[LEASE_STATE_IDX], 0);

  armLease();
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 9, undefined), true);
  state.calls.length = 0;
  assert.equal(methodDispatch.m0(handle, handle, undefined), 4);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId", "methodS0"]);
  assert.equal(env.__ksDirtyLeases.size, 0);
});

test("v8-to-boa string leases defer writes and flush exact UTF-16 code units", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const shell = targetForHandle(env, 11);
  const keyId = internKeyId(env, "text");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), 1);
  const writes = [];
  state.fns.setIdStrBuf = (handle, key, flag) => {
    const len = flag & 0x7fff;
    const ptr = state.stringOffset + 2048;
    const units = flag & 0x8000
      ? new Uint16Array(state.memory.buffer, ptr, len)
      : new Uint8Array(state.memory.buffer, ptr, len);
    writes.push([handle, key, String.fromCharCode(...units)]);
    const grown = new Uint32Array(state.memory.length * 2);
    grown.set(state.memory);
    state.memory = grown;
    return 1;
  };
  for (const value of ["", "abc\0z", "😀\ud800", "😀".repeat(256)]) {
    state.calls.length = 0;
    assert.equal(env.__ksBridgeTrapSet(shell, "text", value, undefined), true);
    assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), value);
    assert.equal(state.calls.length, 0);
    env.__ksFlushDirtyLeases();
    assert.deepEqual(writes.pop(), [11, keyId, value]);
  }
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "text", "a".repeat(513), undefined), true);
  assert.equal(state.calls.at(-1).name, "setIdStrBuf");
});

test("string leases coalesce writes and do not defer non-writable properties", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const shell = targetForHandle(env, 12);
  const keyId = internKeyId(env, "text");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), 1);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "text", "first", undefined), true);
  assert.equal(env.__ksBridgeTrapSet(shell, "text", "last😀", undefined), true);
  assert.equal(state.calls.length, 0);
  state.fns.setIdStrBuf = (handle, key, flag) => {
    assert.equal(handle, 12);
    assert.equal(key, keyId);
    const units = new Uint16Array(state.memory.buffer, state.stringOffset + 2048, flag & 0x7fff);
    assert.equal(String.fromCharCode(...units), "last😀");
    return 1;
  };
  env.__ksFlushBoaLeases();
  assert.equal(state.calls.filter((call) => call.name === "setIdStrBuf").length, 1);

  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), 1);
  state.fns.setIdStrBuf = () => 0;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "text", "denied", undefined), false);
  assert.equal(state.calls.at(-1).name, "setIdStrBuf");
  assert.equal(env.__ksDirtyLeases.size, 0);
});

test("lease state word packs live and dirty bits", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 30;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "state");
  assert.equal(state.memory[LEASE_STATE_IDX], 0);
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 2;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "state", undefined), 2);
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  assert.equal(env.__ksBoaLease.get(handle).flags[keyId], 5);
  assert.equal(env.__ksBridgeTrapSet(shell, "state", 4, undefined), true);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
  state.calls.length = 0;
  env.__ksFlushDirtyLeases();
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId"]);
  env.__ks_boa_lease_flush();
  assert.equal(state.memory[LEASE_STATE_IDX], 0);

  assert.equal(env.__ksBridgeTrapGet(shell, "state", undefined), 2);
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  assert.equal(env.__ksBridgeTrapSet(shell, "state", 5, undefined), true);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
  const thrown = new Error("flush failed");
  state.fns.shimSetId = () => 2;
  state.fns.takeRet = () => thrown;
  assert.throws(() => env.__ksFlushDirtyLeases(), (e) => e === thrown);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
});

test("mru lease cache invalidates when leases are cleared", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 31;
  const shell = targetForHandle(env, handle);
  internKeyId(env, "mru");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 8;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "mru", undefined), 8);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "mru", undefined), 8);
  assert.equal(state.calls.length, 0);
  env.__ksClearBoaLeases();
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "mru", undefined), 8);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
});

test("non-writable lease never caches writes", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 12;
  const shell = targetForHandle(env, handle);
  internKeyId(env, "fixed");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 3;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "fixed", undefined), 3);
  state.fns.shimSetId = () => 0;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "fixed", 4, undefined), false);
  assert.equal(env.__ksBridgeTrapSet(shell, "fixed", 5, undefined), false);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId", "shimSetId"]);
  assert.equal(env.__ksDirtyLeases.size, 0);
  assert.equal(env.__ksBoaLease.get(handle).dirty, null);
});

test("non-leaseable read bumps the lease epoch and invalidates cached handles", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 13;
  const shell = targetForHandle(env, handle);
  const keyA = internKeyId(env, "a");
  const keyB = internKeyId(env, "b");
  const reads = [];
  state.fns.shimGetId = (_handle, keyId) => {
    reads.push(keyId);
    if (keyId === keyA) {
      setLeaseFlags(state, 1);
      return 1;
    }
    setLeaseFlags(state, 0);
    return 2;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "a", undefined), 1);
  const epochBefore = state.memory[LEASE_EPOCH_IDX];
  assert.equal(env.__ksBridgeTrapGet(shell, "b", undefined), 2);
  assert.notEqual(state.memory[LEASE_EPOCH_IDX], epochBefore);
  assert.equal(env.__ksBridgeTrapGet(shell, "a", undefined), 1);
  assert.deepEqual(reads, [keyA, keyB, keyA]);
  assert.equal(env.__ksBoaLease.get(handle).epoch, state.memory[LEASE_EPOCH_IDX]);
  assert.equal(env.__ksBridgeTrapGet(shell, "a", undefined), 1);
  assert.deepEqual(reads, [keyA, keyB, keyA]);
});

test("clean non-leaseable reads preserve leases and hydrated values", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 24;
  const shell = targetForHandle(env, handle);
  const a = internKeyId(env, "a");
  const b = internKeyId(env, "b");
  const reads = [];
  state.fns.shimGetId = (_handle, key) => {
    reads.push(key);
    setLeaseFlags(state, key === a ? 1 : 32);
    return key === a ? 1 : 2;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "a", undefined), 1);
  const lease = env.__ksBoaLease.get(handle);
  lease.newVals = Object.assign(Object.create(null), { hydrated: 7 });
  const epoch = state.memory[LEASE_EPOCH_IDX];
  assert.equal(env.__ksBridgeTrapGet(shell, "b", undefined), 2);
  assert.equal(state.memory[LEASE_EPOCH_IDX], epoch);
  assert.equal(env.__ksBridgeTrapGet(shell, "hydrated", undefined), 7);
  assert.equal(env.__ksBridgeTrapGet(shell, "a", undefined), 1);
  assert.deepEqual(reads, [a, b]);
});

test("nested Boa object handle lease resolves through the slot cache", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 14;
  const shell = targetForHandle(env, handle);
  internKeyId(env, "nested");
  const proxy = { nested: true };
  const slot = 5;
  env.__ks_v8_boa_slot_set(slot, proxy);
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    writeMeta(state, V8_META_IDX, 6, slot);
    return Number.NaN;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "nested", undefined), proxy);
  assert.equal(env.__ksBridgeTrapGet(shell, "nested", undefined), proxy);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
  assert.equal(env.__ksBoaLease.get(handle).flags[internKeyId(env, "nested")], 2);
  env.__ksBoaSlotGens.delete(slot);
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 9;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "nested", undefined), 9);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
  assert.equal(env.__ksBridgeTrapGet(shell, "nested", undefined), 9);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
});

test("lease caps skip new handles while dirty and cap keys per lease", () => {
  const { env, state } = loadBridgePreamble();
  const keyId = internKeyId(env, "k");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  const shells = [];
  for (let h = 1; h <= 512; h++) {
    const shell = targetForHandle(env, h);
    shells.push(shell);
    assert.equal(env.__ksBridgeTrapGet(shell, "k", undefined), 1);
  }
  assert.equal(env.__ksBoaLease.size, 512);
  const extra = targetForHandle(env, 513);
  let injectDirty = false;
  state.fns.shimGetId = () => {
    if (injectDirty) {
      injectDirty = false;
      assert.equal(env.__ksBridgeTrapSet(shells[0], "k", 5, undefined), true);
    }
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  injectDirty = true;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(extra, "k", undefined), 1);
  assert.equal(env.__ksBoaLease.size, 512);
  assert.equal(env.__ksBoaLease.has(513), false);
  assert.equal(env.__ksBoaLease.get(1).dirty[keyId], 5);
  assert.equal(env.__ksDirtyLeases.size, 1);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
  state.fns.shimSetId = () => 1;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(extra, "k", undefined), 1);
  const names = state.calls.map((c) => c.name);
  assert.deepEqual(names, ["shimSetId", "shimGetId"]);
  assert.deepEqual(state.calls[0].args, [1, keyId, 4, 5]);
  assert.equal(env.__ksDirtyLeases.size, 0);
  assert.equal(env.__ksBoaLease.size, 1);
  assert.equal(env.__ksBoaLease.has(513), true);
  assert.equal(env.__ksBridgeTrapGet(extra, "k", undefined), 1);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
});

test("per-lease key cap stops caching beyond 64 keys", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 21;
  const shell = targetForHandle(env, handle);
  const ids = [];
  for (let i = 0; i < 65; i++) ids.push(internKeyId(env, "key" + i));
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 3;
  };
  state.calls.length = 0;
  for (let i = 0; i < 64; i++) {
    assert.equal(env.__ksBridgeTrapGet(shell, "key" + i, undefined), 3);
  }
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.count, 64);
  assert.equal(lease.flags[ids[63]], 1);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "key64", undefined), 3);
  assert.equal(lease.count, 64);
  assert.equal(lease.flags[ids[64]], undefined);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "key0", undefined), 3);
  assert.equal(state.calls.length, 0);
  assert.equal(env.__ksBridgeTrapGet(shell, "key64", undefined), 3);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
});

test("page prototype tampering cannot break or observe lease internals", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 22;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "safe");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 2;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "safe", undefined), 2);
  let intercepted = 0;
  const saved = {
    mapGet: Map.prototype.get,
    mapSet: Map.prototype.set,
    mapClear: Map.prototype.clear,
    setAdd: Set.prototype.add,
    setClear: Set.prototype.clear,
    setForEach: Set.prototype.forEach,
    objectCreate: Object.create,
    gopd: Object.getOwnPropertyDescriptor,
  };
  try {
    Map.prototype.get = () => {
      throw new Error("patched map get");
    };
    Map.prototype.set = () => {
      throw new Error("patched map set");
    };
    Map.prototype.clear = () => {
      throw new Error("patched map clear");
    };
    Set.prototype.add = () => {
      throw new Error("patched set add");
    };
    Set.prototype.clear = () => {
      throw new Error("patched set clear");
    };
    Set.prototype.forEach = () => {
      throw new Error("patched set forEach");
    };
    Object.create = () => {
      throw new Error("patched object create");
    };
    Object.getOwnPropertyDescriptor = () => {
      throw new Error("patched gopd");
    };
    Object.defineProperty(Uint32Array.prototype, "9", {
      configurable: true,
      set() {
        intercepted += 1;
      },
    });
    Object.defineProperty(Object.prototype, "1", {
      configurable: true,
      set() {
        intercepted += 1;
      },
    });
    assert.equal(env.__ksBridgeTrapGet(shell, "safe", undefined), 2);
    state.calls.length = 0;
    assert.equal(env.__ksBridgeTrapSet(shell, "safe", 11, undefined), true);
    assert.equal(state.calls.length, 0);
    state.fns.shimSetId = () => 1;
    env.__ks_boa_lease_flush();
    assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId"]);
    assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 11]);
  } finally {
    delete Uint32Array.prototype[9];
    delete Object.prototype[1];
    Map.prototype.get = saved.mapGet;
    Map.prototype.set = saved.mapSet;
    Map.prototype.clear = saved.mapClear;
    Set.prototype.add = saved.setAdd;
    Set.prototype.clear = saved.setClear;
    Set.prototype.forEach = saved.setForEach;
    Object.create = saved.objectCreate;
    Object.getOwnPropertyDescriptor = saved.gopd;
  }
  assert.equal(intercepted, 0);
  const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  assert.ok(!/globalThis\.__ksBoaLease|ksInternals\.[A-Za-z]*Lease/.test(source));
});

test("post-pass injects lease flush into Boa entry exports only", () => {
  const dir = mkdtempSync(join(tmpdir(), "build-wasm-lease-"));
  try {
    const gluePath = join(dir, "kitesurf_core.js");
    writeFileSync(
      gluePath,
      [
        "export function ks_eval_page(src) {",
        "    return src;",
        "}",
        "export function ks_eval_sync(src) {",
        "    return src;",
        "}",
        "export function ks_bridge_call_s0(handle, tags, this_num) {",
        "    return 1;",
        "}",
        "export function ks_bridge_shim_get_id(handle, key_id) {",
        "    return 2;",
        "}",
        "export function ks_bridge_take_ret() {",
        "    return undefined;",
        "}",
        "export function ks_bridge_pins() {",
        "    return '{}';",
        "}",
      ].join("\n"),
    );
    const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
    const start = source.indexOf("// LEASE-FLUSH-PASS-BEGIN");
    const end = source.indexOf("// LEASE-FLUSH-PASS-END");
    assert.ok(start > 0 && end > start);
    const block = source.slice(start, end);
    const run = () =>
      new Function("resolve", "PKG_DIR", "readFileSync", "writeFileSync", block)(
        (...p) => p.join("/"),
        dir,
        readFileSync,
        writeFileSync,
      );
    run();
    const once = readFileSync(gluePath, "utf8");
    assert.match(once, /^\/\/ BOA-LEASE-FLUSH-MARKER-v1/);
    assert.match(
      once,
      /export function ks_eval_page\(src\) \{\n    __ksFlushBoaLeases\(\);/,
    );
    assert.match(
      once,
      /export function ks_eval_sync\(src\) \{\n    __ksFlushBoaLeases\(\);/,
    );
    assert.match(once, /export function ks_bridge_pins\(\) \{\n    __ksFlushBoaLeases\(\);/);
    const bodyOf = (name) => {
      const match = new RegExp(`export function ${name}\\([^)]*\\) \\{\\n([\\s\\S]*?)\\n\\}`).exec(
        once,
      );
      assert.ok(match, name);
      return match[1];
    };
    for (const name of ["ks_bridge_call_s0", "ks_bridge_shim_get_id", "ks_bridge_take_ret"]) {
      assert.ok(!bodyOf(name).includes("__ksFlushBoaLeases"), name);
    }
    run();
    assert.equal(readFileSync(gluePath, "utf8"), once);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("post-pass rewires pure-scalar Boa bridge imports directly", () => {
  const dir = mkdtempSync(join(tmpdir(), "build-wasm-imports-"));
  try {
    const gluePath = join(dir, "kitesurf_core.js");
    writeFileSync(
      gluePath,
      [
        "const import0 = {",
        "__wbg___ks_v8_get_id_1a2b3c4d: function(arg0, arg1) {",
        "const ret = __ks_v8_get_id(arg0 >>> 0, arg1 >>> 0);",
        "return ret;",
        "},",
        "__wbg___ks_v8_get_idx_deadbeef: function(arg0, arg1) {",
        "const ret = __ks_v8_get_idx(arg0 >>> 0, arg1 >>> 0);",
        "return ret;",
        "},",
        "__wbg___ks_boa_lease_flush_cafebabe: function() {",
        "__ks_boa_lease_flush();",
        "},",
        ...["__ks_v8_set_id_str_id", "__ks_v8_set_id_str_buf"].flatMap((name) => [
          `__wbg_${name}_abcdef12: function(arg0, arg1, arg2) {`,
          `const ret = ${name}(arg0 >>> 0, arg1 >>> 0, arg2 >>> 0);`,
          "return ret;",
          "},",
        ]),
        "__wbg___ks_other_01234567: function(arg0) {",
        "const ret = __ks_other(arg0);",
        "return ret;",
        "},",
        "};",
        "imports.wbg.__wbg___ks_v8_set_id_feedface = function(arg0, arg1, arg2, arg3) {",
        "const ret = __ks_v8_set_id(arg0 >>> 0, arg1 >>> 0, arg2 >>> 0, arg3);",
        "return ret;",
        "};",
      ].join("\n"),
    );
    const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
    const start = source.indexOf("// BOA-DIRECT-IMPORTS-PASS-BEGIN");
    const end = source.indexOf("// BOA-DIRECT-IMPORTS-PASS-END");
    assert.ok(start > 0 && end > start);
    const block = source.slice(start, end);
    const run = () =>
      new Function("resolve", "PKG_DIR", "readFileSync", "writeFileSync", block)(
        (...p) => p.join("/"),
        dir,
        readFileSync,
        writeFileSync,
      );
    run();
    const once = readFileSync(gluePath, "utf8");
    assert.match(once, /^\/\/ BOA-DIRECT-IMPORTS-MARKER-v1/);
    assert.match(once, /__wbg___ks_v8_get_id_1a2b3c4d: __ks_v8_get_id,/);
    assert.match(once, /__wbg___ks_v8_get_idx_deadbeef: __ks_v8_get_idx,/);
    assert.match(once, /__wbg___ks_boa_lease_flush_cafebabe: __ks_boa_lease_flush,/);
    assert.match(once, /imports\.wbg\.__wbg___ks_v8_set_id_feedface = __ks_v8_set_id;/);
    for (const name of ["__ks_v8_set_id_str_id", "__ks_v8_set_id_str_buf"]) {
      assert.ok(once.includes(`__wbg_${name}_abcdef12: ${name},`), name);
    }
    assert.match(once, /__wbg___ks_other_01234567: function\(arg0\)/);
    run();
    assert.equal(readFileSync(gluePath, "utf8"), once);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("ksInternals never exposes wasm linear memory", () => {
  for (const path of [
    "../packages/page-script/src/internal-state.ts",
    "../packages/page-script/src/internals.ts",
    "../packages/page-script/src/globals.ts",
    "./hotpath/bridge-cases.mjs",
  ]) {
    const text = readFileSync(new URL(path, import.meta.url), "utf8");
    assert.ok(!/wasm\.memory/.test(text), `${path}: no wasm.memory reference`);
    assert.ok(!/\bmemory\b/.test(text), `${path}: no memory field exposed to the bridge`);
  }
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

function extractBridgePreamble() {
  const source = readFileSync(new URL("./build-wasm.mjs", import.meta.url), "utf8");
  const marker = "const preamble = `// BRIDGE-TRAMP-MARKER-v1";
  const start = source.indexOf(marker) + "const preamble = `".length;
  const end = source.indexOf("`;", start);
  assert.ok(start > 0 && end > start, "BRIDGE-TRAMP preamble found");
  return source.slice(start, end);
}

function readLeaseFlags(state) {
  return state.memory[HOST_META_IDX + 4];
}

function writeScratchF64(state, index, value) {
  const view = new Float64Array(state.memory.buffer, state.scratchOffset, 256);
  view[index] = value;
}

function writeLvIdxF64(state, index, value) {
  const view = new Float64Array(state.memory.buffer, state.lvIdxOffset, 256);
  view[index] = value;
}

function readLvIdxF64(state, index) {
  return new Float64Array(state.memory.buffer, state.lvIdxOffset, 256)[index];
}

function readConstructPack(state) {
  const idx = state.constructPackOffset >>> 2;
  const count = state.memory[idx];
  const out = [];
  for (let i = 0; i < count; i++) {
    const base = idx + 1 + i * 4;
    out.push({
      keyId: state.memory[base],
      tagWord: state.memory[base + 1],
      lo: state.memory[base + 2],
      hi: state.memory[base + 3],
    });
  }
  return out;
}

function writeNewObjEntry(state, buf, index, key, tag, lo, hi) {
  const base = buf + 6 + index * 36;
  state.memory[base] = tag;
  state.memory[base + 1] = lo;
  state.memory[base + 2] = hi;
  state.memory[base + 3] = key.length;
  for (let j = 0; j < key.length; j += 2) {
    state.memory[base + 4 + j / 2] =
      key.charCodeAt(j) | ((key.charCodeAt(j + 1) || 0) << 16);
  }
}

function readKeyBuf(state) {
  const idx = state.keysOffset >>> 2;
  const count = state.memory[idx];
  return [...state.memory.slice(idx + 1, idx + 1 + count)];
}

test("Proxy wrapper tracks construct and revocable proxies and preserves shape", () => {
  const originalDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  const { env, state } = loadBridgePreamble({ keepProxy: true });
  try {
    assert.equal(state.proxyTrackingActive, true);
    assert.equal(env.__ksProxyWrapper.length, 2);
    assert.equal(env.__ksProxyWrapper.name, "Proxy");
    assert.equal(env.__ksProxyWrapper.revocable.name, "revocable");
    assert.equal(env.__ksProxyWrapper.revocable.length, 2);
    const desc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
    assert.equal(desc.value, env.__ksProxyWrapper);
    assert.equal(desc.writable, true);
    assert.equal(desc.enumerable, false);
    assert.equal(desc.configurable, true);
    const target = { a: 1 };
    const p = new env.__ksProxyWrapper(target, {});
    assert.equal(p.a, 1);
    assert.equal(env.__ksTrackedProxies.has(p), true);
    const rev = env.__ksProxyWrapper.revocable(target, {});
    assert.equal(env.__ksTrackedProxies.has(rev.proxy), true);
    assert.throws(() => new env.__ksProxyWrapper.revocable(target, {}), TypeError);
    assert.throws(() => env.__ksProxyWrapper(target, {}), TypeError);
    assert.equal(typeof env.__ksProxyWrapper.revocable, "function");
  } finally {
    if (originalDesc) Reflect.defineProperty(globalThis, "Proxy", originalDesc);
  }
});

test("non-configurable Proxy fails closed for plain objects but keeps TypedArray leasing", () => {
  const preamble = extractBridgePreamble();
  const memory = new Uint32Array(2048);
  const metaOffset = 16;
  const keysOffset = 64;
  const scratchOffset = 1024;
  const sandbox = {
    wasm: {
      ks_bridge_ret_meta_ptr: () => metaOffset,
      ks_bridge_key_buf_ptr: () => keysOffset,
      ks_bridge_idx_scratch_ptr: () => scratchOffset,
    },
    getUint32ArrayMemory0: () => memory,
    ks_bridge_take_ret: () => undefined,
    ks_bridge_shim_get: () => 0,
    ks_bridge_shim_get_id: () => 0,
    ks_bridge_shim_set: () => true,
    ks_bridge_shim_set_id: () => 1,
    ks_bridge_shim_has: () => false,
    ks_bridge_call_var: () => undefined,
    ks_bridge_call0: () => 0,
    ks_bridge_call1: () => 0,
    ks_bridge_call2: () => 0,
    ks_bridge_call3: () => 0,
    ks_bridge_call_s0: () => 0,
    ks_bridge_call_s1: () => 0,
    ks_bridge_call_s2: () => 0,
    ks_bridge_call_s3: () => 0,
    ks_bridge_method_var: () => undefined,
    ks_bridge_method0: () => 0,
    ks_bridge_method1: () => 0,
    ks_bridge_method2: () => 0,
    ks_bridge_method3: () => 0,
    ks_bridge_method_s0: () => 0,
    ks_bridge_method_s1: () => 0,
    ks_bridge_method_s2: () => 0,
    ks_bridge_method_s3: () => 0,
    ks_bridge_construct_var: () => undefined,
  };
  createContext(sandbox);
  const out = runInContext(
    `Object.defineProperty(globalThis, "Proxy", { configurable: false });
     ${preamble}
     globalThis.__out = {
       active: __ksProxyTrackingActive,
       wrapper: __ksProxyWrapper,
       getLease: __ks_v8_get_id_lease,
       snap: __ks_v8_index_snapshot,
       mirrorSet: __ks_v8_mirror_set,
       keySet: __ks_v8_key_set,
       ta: new Float32Array([1, 2]),
     };`,
    sandbox,
  );
  assert.equal(out.active, false);
  assert.equal(out.wrapper, null);
  assert.equal(out.getLease.toString().length > 0, true);
  out.mirrorSet(0, { a: 1 });
  out.keySet(1, "a");
  assert.equal(out.getLease(0, 1), 0);
  assert.equal(memory[metaOffset / 4 + 4], 0);
  out.mirrorSet(1, out.ta);
  assert.equal(out.snap(1), 1 | (2 << 8));
  const scratch = new Float64Array(memory.buffer, scratchOffset, 2);
  assert.deepEqual([...scratch], [1, 2]);
});

test("prop lease accepts plain data and rejects proxies and accessors", () => {
  const { env, state } = loadBridgePreamble();
  const obj = { a: 1, b: "hi", c: true };
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "c");
  assert.equal(env.__ks_v8_get_id_lease(0, 1), 1);
  assert.equal(readLeaseFlags(state), 1 | 2 | 4 | 8);
  assert.equal(env.__ks_v8_get_id_lease(0, 2), Number.NaN);
  assert.equal(env.__ks_host_take_val(), "hi");
  assert.equal(env.__ks_v8_get_id_lease(0, 3), Number.NaN);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 3, gen: 0, handle: 0 });

  const fixed = {};
  Object.defineProperty(fixed, "k", { value: 9, writable: false, enumerable: true, configurable: false });
  env.__ks_v8_mirror_set(1, fixed);
  env.__ks_v8_key_set(4, "k");
  assert.equal(env.__ks_v8_get_id_lease(1, 4), 9);
  assert.equal(readLeaseFlags(state), 1 | 4);

  let getterCalls = 0;
  const accessor = {};
  Object.defineProperty(accessor, "g", {
    enumerable: true,
    get() {
      getterCalls += 1;
      return 5;
    },
  });
  env.__ks_v8_mirror_set(2, accessor);
  env.__ks_v8_key_set(5, "g");
  assert.equal(env.__ks_v8_get_id_lease(2, 5), 0);
  assert.equal(readLeaseFlags(state), 0);
  assert.equal(getterCalls, 0);
  assert.equal(env.__ks_v8_get_id(2, 5), 5);
  assert.equal(getterCalls, 1);

  const inherited = Object.create({ p: 7 });
  env.__ks_v8_mirror_set(3, inherited);
  env.__ks_v8_key_set(6, "p");
  assert.equal(env.__ks_v8_get_id_lease(3, 6), 7);
  assert.equal(readLeaseFlags(state), 1 | 256);
  const bare = Object.create(null);
  bare.q = 8;
  env.__ks_v8_mirror_set(4, bare);
  env.__ks_v8_key_set(7, "q");
  assert.equal(env.__ks_v8_get_id_lease(4, 7), 8);

  let trapCalls = 0;
  const proxied = { x: 1 };
  const proxy = new env.__ksProxyWrapper(proxied, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
  });
  env.__ks_v8_mirror_set(5, proxy);
  env.__ks_v8_key_set(8, "x");
  assert.equal(env.__ks_v8_get_id_lease(5, 8), 0);
  assert.equal(trapCalls, 0);
  assert.equal(env.__ks_v8_get_id(5, 8), 1);
  assert.equal(trapCalls, 1);

  const shell = { x: 1 };
  env.__ksTargetHandles.set(shell, 42);
  env.__ks_v8_mirror_set(6, shell);
  assert.equal(env.__ks_v8_get_id_lease(6, 8), 0);
});

test("property leases distinguish inherited data and cached V8 functions", () => {
  const { env, state } = loadBridgePreamble();
  function method() {}
  const proto = { method, number: 12 };
  const obj = Object.create(proto);
  obj.own = method;
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "method");
  env.__ks_v8_key_set(2, "own");
  env.__ks_v8_key_set(3, "number");
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(0, 1, 1)));
  assert.equal(readLeaseFlags(state), 16);
  assert.equal(env.__ks_host_take_val(), method);
  env.__ksV8FnHandles.set(method, U32 + 23);
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(0, 1, 1)));
  assert.equal(readLeaseFlags(state), 1 | 256 | 512);
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 12, gen: 1, handle: U32 + 23 });
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(0, 2, 1)));
  assert.equal(readLeaseFlags(state), 1 | 2 | 4 | 8 | 512);
  assert.equal(env.__ks_v8_get_id_lease(0, 3), 12);
  assert.equal(readLeaseFlags(state), 1 | 256);
  proto.number = 20;
  assert.equal(env.__ks_v8_get_id_lease(0, 3), 20);
  assert.equal(readLeaseFlags(state), 1 | 256);
  obj.number = 33;
  assert.equal(env.__ks_v8_get_id_lease(0, 3), 33);
  assert.equal(readLeaseFlags(state), 15);
});

test("inherited leases reject accessors and proxy prototypes", () => {
  const { env, state } = loadBridgePreamble();
  let calls = 0;
  const proto = {};
  Object.defineProperty(proto, "value", { get() { calls++; return 7; } });
  env.__ks_v8_key_set(1, "value");
  env.__ks_v8_mirror_set(0, Object.create(proto));
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 0), 0);
  assert.equal(calls, 0);
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 1), 7);
  assert.equal(calls, 1);
  assert.equal(readLeaseFlags(state), 16 | 64);
  const proxy = new env.__ksProxyWrapper({ value: 9 }, {
    getOwnPropertyDescriptor() { calls++; throw Error("trap"); },
  });
  env.__ks_v8_mirror_set(1, Object.create(proxy));
  assert.equal(env.__ks_v8_get_id_lease(1, 1, 0), 0);
  assert.equal(calls, 1);
});

test("class instance own data leases reject proxy prototype chains", () => {
  const { env, state } = loadBridgePreamble();
  class Item {
    constructor() {
      this.value = 12;
    }
  }
  env.__ks_v8_key_set(1, "value");
  env.__ks_v8_mirror_set(0, new Item());
  assert.equal(env.__ks_v8_get_id_lease(0, 1), 12);
  assert.equal(readLeaseFlags(state), 15);

  let traps = 0;
  const proto = new env.__ksProxyWrapper({}, {
    getPrototypeOf() {
      traps++;
      return null;
    },
  });
  env.__ks_v8_mirror_set(1, Object.assign(Object.create(proto), { value: 4 }));
  assert.equal(env.__ks_v8_get_id_lease(1, 1), 0);
  assert.equal(traps, 0);
});

test("scalar dispatch passes Boa proxy handles and falls back on scalar misses", () => {
  const { env, state } = loadBridgePreamble();
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  const proxy = {};
  env.__ksOurV8.set(proxy, 42);
  assert.equal(callDispatch.c1(7, undefined, proxy), 0);
  assert.deepEqual(state.calls.at(-1).args, [7, 160, 0, 42]);
  assert.equal(callDispatch.c2(7, undefined, proxy, 8), 0);
  assert.deepEqual(state.calls.at(-1).args, [7, 1184, 0, 42, 8]);

  state.fns.callS1 = () => {
    writeMeta(state, V8_META_IDX, 10, 0);
    return NaN;
  };
  state.fns.call1 = () => 17;
  assert.equal(callDispatch.c1(7, undefined, proxy), 17);
  assert.equal(state.calls.at(-1).name, "call1");
});

test("scalar miss detection refreshes memory after the metadata pointer call", () => {
  const { env, state } = loadBridgePreamble({
    metaPtr(state) {
      const old = state.memory;
      state.memory = new Uint32Array(old);
      old.fill(0);
    },
  });
  const [dispatch] = env.__ks_bridge_tramp_shims();
  const proxy = {};
  env.__ksOurV8.set(proxy, 42);
  state.fns.callS1 = () => {
    writeMeta(state, V8_META_IDX, 10, 0);
    return NaN;
  };
  state.fns.call1 = () => 17;
  assert.equal(dispatch.c1(7, undefined, proxy), 17);
});

test("direct trap flags use the memory view after the metadata pointer call", () => {
  const { env, state } = loadBridgePreamble({
    metaPtr(state) {
      const old = state.memory;
      state.memory = new Uint32Array(old);
      old.fill(0);
    },
  });
  env.__ks_v8_mirror_set(0, new env.__ksProxyWrapper({ value: 1 }, {}));
  env.__ks_v8_key_set(1, "value");
  assert.equal(env.__ks_v8_has_id(0, 1), 1);
  assert.equal(readLeaseFlags(state), 1);
});

test("prop lease object values are plain objects, arrays or TypedArrays only", () => {
  const { env, state } = loadBridgePreamble();
  const child = { z: 3 };
  const ta = new Float32Array([4, 5]);
  const arr = [1, 2];
  class SubArr extends Array {}
  const sub = new SubArr(1, 2);
  env.__ks_v8_mirror_set(0, { child, ta, arr, sub });
  env.__ks_v8_key_set(1, "child");
  env.__ks_v8_key_set(2, "ta");
  env.__ks_v8_key_set(3, "arr");
  env.__ks_v8_key_set(4, "sub");
  for (const [keyId, value] of [
    [1, child],
    [2, ta],
    [3, arr],
  ]) {
    const r = env.__ks_v8_get_id_lease(0, keyId);
    assert.ok(Number.isNaN(r));
    assert.equal(readLeaseFlags(state), 15);
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 0 });
    assert.equal(env.__ks_host_take_val(), value);
  }
  assert.equal(env.__ks_v8_get_id_lease(0, 4), 0);
  assert.equal(readLeaseFlags(state), 0);

  // Plain Array.length is virtually read-leased; absent plain keys do not poison hints.
  env.__ks_v8_mirror_set(5, arr);
  env.__ks_v8_key_set(5, "length");
  assert.equal(env.__ks_v8_get_id_lease(5, 5, 0), 2);
  assert.equal(readLeaseFlags(state), 1 | 128);
  env.__ks_v8_mirror_set(6, sub);
  assert.equal(env.__ks_v8_get_id_lease(6, 5, 0), 0);

  const attrs = { id: "a" };
  env.__ks_v8_mirror_set(7, attrs);
  env.__ks_v8_key_set(6, "data-i");
  assert.equal(env.__ks_v8_get_id_lease(7, 6, 0), 0);
  assert.equal(readLeaseFlags(state), 1024);
  const sealed = Object.preventExtensions({ id: "b" });
  env.__ks_v8_mirror_set(8, sealed);
  assert.equal(env.__ks_v8_get_id_lease(8, 6, 0), 0);
  assert.equal(readLeaseFlags(state), 0);
  attrs["data-i"] = "42";
  const got = env.__ks_v8_get_id_lease(7, 6, 0);
  assert.ok(Number.isNaN(got));
  assert.equal(readLeaseFlags(state), 15);
  assert.equal(env.__ks_host_take_val(), "42");
});

test("index snapshot leases real TypedArrays and rejects proxies, detached, huge and aliased views", () => {
  const { env, state } = loadBridgePreamble();
  const f32 = new Float32Array([1.5, -2.25, 3.5]);
  env.__ks_v8_mirror_set(0, f32);
  assert.equal(env.__ks_v8_index_snapshot(0), 1 | (3 << 8));
  assert.equal(state.memory[HOST_META_IDX + 7] !== 0, true);
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 3);
  assert.deepEqual([...scratch], [1.5, -2.25, 3.5]);

  const buf = new ArrayBuffer(16);
  const a = new Float32Array(buf);
  a[0] = 1;
  const b = new Uint8Array(buf);
  env.__ks_v8_mirror_set(1, a);
  env.__ks_v8_mirror_set(2, b);
  assert.equal(env.__ks_v8_index_snapshot(1), 1 | (4 << 8));
  const firstId = state.memory[HOST_META_IDX + 7];
  assert.equal(env.__ks_v8_index_snapshot(2), 3 | (16 << 8));
  const secondId = state.memory[HOST_META_IDX + 7];
  assert.equal(firstId, secondId);
  const other = new Float64Array(2);
  env.__ks_v8_mirror_set(3, other);
  assert.equal(env.__ks_v8_index_snapshot(3), 5 | (2 << 8));
  assert.notEqual(state.memory[HOST_META_IDX + 7], firstId);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(f32, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
  });
  env.__ks_v8_mirror_set(4, proxy);
  assert.equal(env.__ks_v8_index_snapshot(4), 0);
  assert.equal(trapCalls, 0);

  const detachedBuf = new ArrayBuffer(16);
  const detached = new Float32Array(detachedBuf);
  structuredClone(detachedBuf, { transfer: [detachedBuf] });
  env.__ks_v8_mirror_set(5, detached);
  assert.equal(env.__ks_v8_index_snapshot(5), 0);

  const huge = new Float32Array(257);
  env.__ks_v8_mirror_set(6, huge);
  assert.equal(env.__ks_v8_index_snapshot(6), 0);
  const max = new Float32Array(256);
  env.__ks_v8_mirror_set(7, max);
  assert.equal(env.__ks_v8_index_snapshot(7), 1 | (256 << 8));
});

test("index snapshot leases dense numeric Arrays and rejects holes, accessors and proxies", () => {
  const { env, state } = loadBridgePreamble();
  const arr = [1, 2.5, -0.5];
  env.__ks_v8_mirror_set(0, arr);
  assert.equal(env.__ks_v8_index_snapshot(0), 10 | (3 << 8));
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 3);
  assert.deepEqual([...scratch], [1, 2.5, -0.5]);

  const holey = new Array(3);
  holey[0] = 1;
  holey[2] = 3;
  env.__ks_v8_mirror_set(1, holey);
  assert.equal(env.__ks_v8_index_snapshot(1), 0);

  let getterCalls = 0;
  const accessor = [1, 2];
  Object.defineProperty(accessor, 0, {
    enumerable: true,
    configurable: true,
    get() {
      getterCalls += 1;
      return 1;
    },
  });
  env.__ks_v8_mirror_set(2, accessor);
  assert.equal(env.__ks_v8_index_snapshot(2), 0);
  assert.equal(getterCalls, 0);

  const nonWritable = [1, 2];
  Object.defineProperty(nonWritable, 0, { value: 1, writable: false, enumerable: true, configurable: true });
  env.__ks_v8_mirror_set(3, nonWritable);
  assert.equal(env.__ks_v8_index_snapshot(3), 0);

  const mixed = [1, {}];
  env.__ks_v8_mirror_set(4, mixed);
  assert.equal(env.__ks_v8_index_snapshot(4), 0);

  const customProto = [1, 2];
  Object.setPrototypeOf(customProto, {});
  env.__ks_v8_mirror_set(5, customProto);
  assert.equal(env.__ks_v8_index_snapshot(5), 0);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper([1, 2], {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
  });
  env.__ks_v8_mirror_set(6, proxy);
  assert.equal(env.__ks_v8_index_snapshot(6), 0);
  assert.equal(trapCalls, 0);
});

test("object array snapshots require dense cached weak handles and safe prototypes", () => {
  const { env, state } = loadBridgePreamble();
  const a = {};
  const b = {};
  env.__ksV8BoaCache.set(a, U32 + 7);
  env.__ksV8BoaCache.set(b, 42);
  const arr = [a, b];
  env.__ks_v8_mirror_set(0, arr);
  assert.equal(env.__ks_v8_index_snapshot(0), 11 | (2 << 8));
  assert.deepEqual([...new Float64Array(state.memory.buffer, state.scratchOffset, 2)], [U32 + 7, 42]);

  delete arr[1];
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  arr[1] = {};
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  env.__ksV8BoaCache.set(b, Number.MAX_SAFE_INTEGER + 1);
  arr[1] = b;
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  env.__ksV8BoaCache.set(b, 42);
  arr[1] = b;
  Object.defineProperty(arr, "1", { get() { throw Error("getter"); }, configurable: true });
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  const proxy = new env.__ksProxyWrapper([a, b], {});
  env.__ks_v8_mirror_set(1, proxy);
  assert.equal(env.__ks_v8_index_snapshot(1), 0);
  env.__ks_v8_mirror_set(2, [a, b]);
  Object.defineProperty(Array.prototype, "98765", { set() {}, configurable: true });
  try {
    assert.equal(env.__ks_v8_index_snapshot(2), 0);
  } finally {
    delete Array.prototype[98765];
  }
  assert.equal(env.__ks_v8_index_snapshot(2), 11 | (2 << 8));
});

test("index flush round-trips scratch values through Float32Array, Array and integer views", () => {
  const { env, state } = loadBridgePreamble();
  const f32 = new Float32Array(3);
  const arr = [0, 0, 0];
  const i32 = new Int32Array(3);
  const u8 = new Uint8Array(3);
  env.__ks_v8_mirror_set(0, f32);
  env.__ks_v8_mirror_set(1, arr);
  env.__ks_v8_mirror_set(2, i32);
  env.__ks_v8_mirror_set(3, u8);
  [0.1, Math.fround(0.1), -0.0].forEach((v, i) => writeScratchF64(state, i, v));
  assert.equal(env.__ks_v8_index_flush(0, 3), 1);
  assert.equal(f32[0], Math.fround(0.1));
  assert.equal(f32[1], Math.fround(0.1));
  assert.equal(Object.is(f32[2], -0), true);
  [7, 300, -5].forEach((v, i) => writeScratchF64(state, i, v));
  assert.equal(env.__ks_v8_index_flush(1, 3), 1);
  assert.deepEqual([...arr], [7, 300, -5]);
  [2147483648, -1, 123.9].forEach((v, i) => writeScratchF64(state, i, v));
  assert.equal(env.__ks_v8_index_flush(2, 3), 1);
  assert.deepEqual([...i32], [-2147483648, -1, 123]);
  [300, -1, 255.9].forEach((v, i) => writeScratchF64(state, i, v));
  assert.equal(env.__ks_v8_index_flush(3, 3), 1);
  assert.deepEqual([...u8], [44, 255, 255]);
});

test("enum snapshot lists own enumerable string data keys and rejects unsafe shapes", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "hidden");
  const obj = { a: 1, hidden: 2, b: 3 };
  Object.defineProperty(obj, "hidden", { enumerable: false });
  obj[Symbol("s")] = 4;
  env.__ks_v8_mirror_set(0, obj);
  assert.equal(env.__ks_v8_enum_snapshot(0), 2);
  assert.deepEqual(readKeyBuf(state), [1, 2]);

  const bare = Object.create(null);
  bare.a = 1;
  env.__ks_v8_mirror_set(1, bare);
  assert.equal(env.__ks_v8_enum_snapshot(1), 1);
  assert.deepEqual(readKeyBuf(state), [1]);

  const custom = Object.create({ inherited: 1 });
  custom.a = 1;
  env.__ks_v8_mirror_set(2, custom);
  assert.equal(env.__ks_v8_enum_snapshot(2), 0);

  const accessor = {};
  Object.defineProperty(accessor, "a", { enumerable: true, get: () => 1 });
  env.__ks_v8_mirror_set(3, accessor);
  assert.equal(env.__ks_v8_enum_snapshot(3), 0);

  const unknown = { missing: 1 };
  env.__ks_v8_mirror_set(4, unknown);
  assert.equal(env.__ks_v8_enum_snapshot(4), 0);

  const big = {};
  for (let i = 0; i < 65; i++) big["k" + i] = i;
  env.__ks_v8_mirror_set(5, big);
  assert.equal(env.__ks_v8_enum_snapshot(5), 0);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper({ a: 1 }, {
    ownKeys(t) {
      trapCalls += 1;
      return Reflect.ownKeys(t);
    },
  });
  env.__ks_v8_mirror_set(6, proxy);
  assert.equal(env.__ks_v8_enum_snapshot(6), 0);
  assert.equal(trapCalls, 0);

  Object.defineProperty(Object.prototype, "polluted", { value: 1, enumerable: true, configurable: true });
  try {
    env.__ks_v8_mirror_set(7, { a: 1 });
    assert.equal(env.__ks_v8_enum_snapshot(7), 0);
  } finally {
    delete Object.prototype.polluted;
  }
});

test("boa proxy slot tag 12 resolves through the weak slot table", () => {
  const { env, state } = loadBridgePreamble();
  const proxy = { proxy: true };
  const slot = 5;
  env.__ks_v8_boa_slot_set(slot, proxy);
  let seen = null;
  env.__ks_v8_mirror_set(0, function (a0, a1) {
    "use strict";
    seen = [this, a0, a1];
    return 7;
  });
  assert.equal(env.__ks_v8_call_s2(0, 12 | (4 << 4) | (0 << 8), slot, 42, 0), 7);
  assert.deepEqual(seen, [proxy, 42, undefined]);
  assert.equal(env.__ks_v8_call_s2(0, 0 | (12 << 4) | (4 << 8), 0, slot, 42), 7);
  assert.deepEqual(seen, [undefined, proxy, 42]);

  const target = {};
  env.__ksV8Mirror[3] = target;
  env.__ks_v8_key_set(2, "p");
  assert.equal(env.__ks_v8_set_id(3, 2, 12, slot), 1);
  assert.equal(target.p, proxy);
  assert.ok(state.calls.every((call) => call.name !== "shimGet"));
});

test("key id dictionary is null-prototype and safe for prototype names", () => {
  const { env, state } = loadBridgePreamble();
  assert.equal(Object.getPrototypeOf(env.__ksKeyIdObj), null);
  const keys = ["__proto__", "constructor", "toString", "hasOwnProperty", "valueOf"];
  const ids = keys.map((key) => env.__ksInternKey(key) & 0x7fffffff);
  for (let i = 0; i < keys.length; i++) {
    assert.ok(ids[i] > 0, keys[i]);
    assert.equal(env.__ksKeyIdObj[keys[i]], ids[i]);
    assert.equal(env.__ksInternKey(keys[i]), ids[i]);
  }
  const target = {};
  env.__ksTargetHandles.set(target, 5);
  state.fns.shimGetId = () => 1;
  state.calls.length = 0;
  for (const key of keys) {
    env.__ksBridgeTrapGet(target, key, undefined);
  }
  assert.deepEqual(
    state.calls.map((call) => call.args[1]),
    ids,
  );
});

test("repeated dirty lease writes skip wasm memory writes", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 40;
  const shell = targetForHandle(env, handle);
  const keyId = internKeyId(env, "count");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "count", undefined), 1);
  const backing = state.memory;
  const writes = [];
  state.memory = new Proxy(backing, {
    get(target, prop) {
      return Reflect.get(target, prop);
    },
    set(target, prop, value) {
      writes.push([prop, value]);
      return Reflect.set(target, prop, value);
    },
  });
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 5, undefined), true);
  assert.deepEqual(writes, [[String(LEASE_STATE_IDX), 3]]);
  writes.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 6, undefined), true);
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 7, undefined), true);
  assert.equal(writes.length, 0);
  assert.equal(env.__ksBoaLease.get(handle).dirty[keyId], 7);
  state.memory = backing;
});

test("get_id_lease executes non-leaseable getter in one crossing when fallback allowed", () => {
  const { env, state } = loadBridgePreamble();
  let calls = 0;
  const obj = {
    get next() {
      calls += 1;
      return 99 + calls;
    },
  };
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "next");
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 0), 0);
  assert.equal(calls, 0);
  assert.equal(state.memory[state.metaOffset / 4 + 4], 0);

  assert.equal(env.__ks_v8_get_id_lease(0, 1, 1), 100);
  assert.equal(calls, 1);
  assert.equal(state.memory[state.metaOffset / 4 + 4], 16 | 64);
});

test("scalar call retries with full JS values on V8_RET_SCALAR_MISS", () => {
  const { env, state } = loadBridgePreamble();
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  const hostObj = { label: "host" };
  env.__ksV8BoaCache.set(hostObj, 77);
  state.fns.callS1 = () => {
    state.memory[state.metaOffset / 4 + 2] = 10;
    state.memory[state.metaOffset / 4 + 3] = 0;
    return Number.NaN;
  };
  state.fns.call1 = (_h, _tags, _th, _t, _h0, a0) => (a0 === hostObj ? 42 : -1);
  state.calls.length = 0;
  assert.equal(callDispatch.c1(9, undefined, hostObj), 42);
  assert.deepEqual(
    state.calls.map((c) => c.name),
    ["callS1", "call1"],
  );
});

function f64Words(value) {
  const buffer = new ArrayBuffer(8);
  new Float64Array(buffer)[0] = value;
  const words = new Uint32Array(buffer);
  return [words[0], words[1]];
}

test("new Boa returns register weak proxies and hydrate scalar reads until mutation or epoch change", () => {
  const registered = [];
  const original = FinalizationRegistry.prototype.register;
  let loaded;
  try {
    FinalizationRegistry.prototype.register = function (target, held) {
      registered.push({ target, held });
      return Reflect.apply(original, this, [target, held]);
    };
    loaded = loadBridgePreamble();
  } finally {
    FinalizationRegistry.prototype.register = original;
  }
  const { env, state } = loaded;
  const handler = {
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
    has: env.__ksBridgeTrapHas,
  };
  const registry = new FinalizationRegistry(() => {});
  env.__ks_bridge_set_handler(handler);
  assert.equal(env.__ks_bridge_set_fr({}), false);
  assert.equal(env.__ks_bridge_set_fr(registry), true);
  const handle = 2 * U32 + 11;
  const slot = 3 * U32 + 22;
  const buf = 1024;
  state.memory[V8_META_IDX] = 11;
  state.memory[V8_META_IDX + 1] = buf * 4;
  state.memory[buf] = handle >>> 0;
  state.memory[buf + 1] = 2;
  state.memory[buf + 2] = slot >>> 0;
  state.memory[buf + 3] = 3;
  state.memory[buf + 4] = 0;
  state.memory[buf + 5] = 4;
  env.__ks_v8_str_set(7, "cached");
  const entries = [
    ["a", 4, ...f64Words(-0)],
    ["b", 5, 7, 0],
    ["\ud800", 0, 0, 0],
    ["__proto__", 3, 0, 0],
  ];
  for (const [i, [key, tag, lo, hi]] of entries.entries()) {
    const base = buf + 6 + i * 36;
    state.memory[base] = tag;
    state.memory[base + 1] = lo;
    state.memory[base + 2] = hi;
    state.memory[base + 3] = key.length;
    for (let j = 0; j < key.length; j += 2) {
      state.memory[base + 4 + j / 2] =
        key.charCodeAt(j) | ((key.charCodeAt(j + 1) || 0) << 16);
    }
  }
  state.calls.length = 0;
  const proxy = env.__ksV8Ret(NaN);
  assert.equal(env.__ks_v8_boa_slot_deref(slot), proxy);
  assert.equal(env.__ks_v8_boa_slot_deref(slot + U32), undefined);
  assert.equal(env.__ksOurV8.get(proxy), handle);
  assert.equal(registered.length, 1);
  assert.equal(registered[0].target, proxy);
  assert.equal(registered[0].held, slot);
  assert.equal(Array.isArray(registered[0].held), false);
  const oldDeref = WeakRef.prototype.deref;
  try {
    WeakRef.prototype.deref = () => { throw new Error("page patched deref"); };
    assert.equal(env.__ks_v8_boa_slot_deref(slot), proxy);
  } finally {
    WeakRef.prototype.deref = oldDeref;
  }
  assert.ok(Object.is(proxy.a, -0));
  assert.equal(proxy.b, "cached");
  assert.equal(proxy["\ud800"], undefined);
  assert.equal(proxy.__proto__, true);
  assert.equal("a" in proxy, true);
  assert.equal("\ud800" in proxy, true);
  assert.deepEqual(state.calls, []);
  state.fns.shimGet = () => 99;
  state.fns.shimGetId = () => 99;
  state.fns.shimHas = () => false;
  assert.equal("missing" in proxy, false);
  assert.equal("missing" in proxy, false);
  assert.equal(Symbol.iterator in proxy, false);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimHas", "shimHas", "shimHas"]);
  state.calls.length = 0;
  state.memory[LEASE_EPOCH_IDX]++;
  assert.equal("a" in proxy, false);
  assert.equal(proxy.a, 99);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimHas", "shimGetId"]);

  state.memory[V8_META_IDX] = 11;
  state.memory[V8_META_IDX + 1] = buf * 4;
  state.memory[buf + 2] = 23;
  state.memory[buf + 4] = 1;
  state.memory[buf + 5] = 0;
  const array = env.__ksV8Ret(NaN);
  assert.equal(Array.isArray(array), true);
  assert.equal(env.__ks_v8_boa_slot_deref(3 * U32 + 23), array);
  assert.equal(registered[1].held, 3 * U32 + 23);
  assert.equal(Array.isArray(registered[1].held), false);

  state.memory[V8_META_IDX] = 11;
  state.memory[V8_META_IDX + 1] = buf * 4;
  state.memory[buf + 2] = 24;
  state.memory[buf + 4] = 0;
  state.memory[buf + 5] = 4;
  const mutable = env.__ksV8Ret(NaN);
  assert.equal(mutable.b, "cached");
  mutable.a = 12;
  state.fns.shimHas = () => false;
  assert.equal("b" in mutable, false);
  state.fns.shimGet = () => 88;
  state.fns.shimGetId = () => 88;
  assert.equal(mutable.b, 88);
});

test("new Boa method returns keep their weak identity, name and dispatch", () => {
  const registered = [];
  const original = FinalizationRegistry.prototype.register;
  let loaded;
  try {
    FinalizationRegistry.prototype.register = function (target, held) {
      registered.push([target, held]);
      return Reflect.apply(original, this, [target, held]);
    };
    loaded = loadBridgePreamble({ ascii: true });
  } finally {
    FinalizationRegistry.prototype.register = original;
  }
  const { env, state } = loaded;
  assert.equal(env.__ks_bridge_set_fr(new FinalizationRegistry(() => {})), true);
  const buf = 300;
  const fnHandle = 2 * U32 + 12;
  const receiver = 3 * U32 + 13;
  const slot = 4 * U32 + 14;
  const names = [["named", 10], ["méthod😀", 9], ["", 0]];
  for (const [index, [name, tag]] of names.entries()) {
    state.memory.set([12, buf * 4], V8_META_IDX);
    state.memory.set([12, 2, 13, 3, 14 + index, 4, tag, name.length], buf);
    const bytes = new Uint8Array(state.memory.buffer, state.stringOffset, name.length * 2);
    if (tag === 10) {
      for (let i = 0; i < name.length; i++) bytes[i] = name.charCodeAt(i);
    } else {
      const units = new Uint16Array(state.memory.buffer, state.stringOffset, name.length);
      for (let i = 0; i < name.length; i++) units[i] = name.charCodeAt(i);
    }
    const fn = env.__ksV8Ret(NaN);
    assert.equal(fn.length, 0);
    assert.equal(fn.name, name);
    assert.deepEqual(Object.getOwnPropertyDescriptor(fn, "name"), {
      value: name, writable: false, enumerable: false, configurable: true,
    });
    assert.equal(fn.__ks_boa_handle_unwrap_7f2a__, fnHandle);
    assert.equal(env.__ksOurV8.get(fn), fnHandle);
    assert.equal(env.__ks_v8_boa_slot_deref(slot + index), fn);
    assert.deepEqual(registered[index], [fn, slot + index]);
    assert.equal(Array.isArray(registered[index][1]), false);
    const self = {};
    env.__ksOurV8.set(self, 80);
    for (let n = 0; n <= 3; n++) {
      state.fns[`methodS${n}`] = () => 20 + n;
      assert.equal(fn.call(self, ...[1, 2, 3].slice(0, n)), 20 + n);
      const args = state.calls.at(-1).args;
      assert.equal(args[0], fnHandle);
      assert.equal(args[1], receiver);
    }
    state.fns.methodVar = (fh, rh, args, thisArg) => [fh, rh, args, thisArg];
    assert.deepEqual(fn.call(self, 1, 2, 3, 4), [fnHandle, receiver, [1, 2, 3, 4], self]);
  }
});

test("new method leases use weak slots and preserve other live values", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  env.__ks_bridge_set_fr(new FinalizationRegistry(() => {}));
  const shell = targetForHandle(env, 31);
  const key = internKeyId(env, "method");
  const buf = 300;
  state.fns.shimGetId = () => {
    state.memory.set([12, buf * 4], V8_META_IDX);
    state.memory.set([41, 0, 31, 0, 52, 0, 0, 0], buf);
    setLeaseFlags(state, 1);
    return NaN;
  };
  const lease = env.__ksLeaseEnsure(31);
  lease.newVals = Object.assign(Object.create(null), { value: 7 });
  const method = env.__ksBridgeTrapGet(shell, "method", undefined);
  assert.equal(env.__ksBridgeTrapGet(shell, "method", undefined), method);
  assert.equal(env.__ksBridgeTrapGet(shell, "value", undefined), 7);
  assert.equal(lease.flags[key] & 3, 2);
  assert.equal(lease.vals[key], 52);
  assert.equal(state.calls.filter((call) => call.name === "shimGetId").length, 1);
});

test("new method minting ignores inherited setters and descriptor getters", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_bridge_set_fr(new FinalizationRegistry(() => {}));
  const buf = 300;
  state.memory.set([12, buf * 4], V8_META_IDX);
  state.memory.set([41, 0, 31, 0, 52, 0, 0, 0], buf);
  let calls = 0;
  let dispatchCalls = 0;
  let descriptorCalls = 0;
  Object.defineProperty(Function.prototype, "__ks_boa_handle_unwrap_7f2a__", {
    configurable: true,
    set() { calls++; },
  });
  Object.defineProperty(Function.prototype, "m0", {
    configurable: true,
    set() { dispatchCalls++; },
  });
  Object.defineProperty(Object.prototype, "get", {
    configurable: true,
    get() { descriptorCalls++; return undefined; },
  });
  let method;
  try {
    method = env.__ksV8Ret(NaN);
  } finally {
    delete Function.prototype.__ks_boa_handle_unwrap_7f2a__;
    delete Function.prototype.m0;
    delete Object.prototype.get;
  }
  assert.equal(calls, 0);
  assert.equal(dispatchCalls, 0);
  assert.equal(descriptorCalls, 0);
  assert.equal(method.__ks_boa_handle_unwrap_7f2a__, 41);
});

test("scalar constructor dispatch uses raw arities and retries misses with original arguments", () => {
  const { env, state } = loadBridgePreamble();
  const [, construct] = env.__ks_bridge_tramp_shims();
  for (let n = 0; n <= 3; n++) state.fns[`constructS${n}`] = () => 20 + n;
  assert.equal(construct.c0(5), 20);
  assert.equal(construct.c1(5, 1), 21);
  assert.equal(construct.c2(5, 1, 2), 22);
  assert.equal(construct.c3(5, 1, 2, 3), 23);
  assert.deepEqual(state.calls.map((c) => c.args), [
    [5], [5, 4, 1], [5, 0x44, 1, 2], [5, 0x444, 1, 2, 3],
  ]);
  assert.equal(construct(5, [1, 2]), 22);
  const arg = {};
  env.__ksV8BoaCache.set(arg, 9);
  state.fns.constructS1 = () => {
    state.memory[V8_META_IDX] = 10;
    return NaN;
  };
  state.fns.constructVar = (_handle, args) => args[0];
  assert.equal(construct.c1(5, arg), arg);
  assert.deepEqual(state.calls.slice(-2).map((c) => c.name), ["constructS1", "constructVar"]);
  state.fns.constructS0 = () => {
    state.memory[V8_META_IDX] = 8;
    return NaN;
  };
  const error = new Error("constructor failed");
  state.fns.takeRet = () => error;
  assert.throws(() => construct.c0(5), (e) => e === error);
});

test("scalar constructor dispatch binds raw wasm exports", () => {
  const calls = [];
  const rawWasm = { ks_bridge_shim_get_id: () => 0 };
  for (let i = 0; i <= 3; i++) {
    rawWasm[`ks_bridge_construct_s${i}`] = (...args) => {
      calls.push(args);
      return i + 100;
    };
  }
  const { env, state } = loadBridgePreamble({ rawWasm });
  const [, construct] = env.__ks_bridge_tramp_shims();
  assert.equal(construct.c0(8), 100);
  assert.equal(construct.c1(8, 1), 101);
  assert.equal(construct.c2(8, 1, 2), 102);
  assert.equal(construct.c3(8, 1, 2, 3), 103);
  assert.deepEqual(calls, [[8], [8, 4, 1], [8, 0x44, 1, 2], [8, 0x444, 1, 2, 3]]);
  assert.deepEqual(state.calls, []);
});

test("long scalar call dispatch preserves arguments and retries misses", () => {
  const { env, state } = loadBridgePreamble();
  const [call] = env.__ks_bridge_tramp_shims();
  state.fns.callS4 = () => 4;
  state.fns.callS5 = () => 5;
  assert.equal(call.c4(8, undefined, 1, 2, 3, 4), 4);
  assert.equal(call.c5(8, undefined, 1, 2, 3, 4, 5), 5);
  assert.deepEqual(state.calls.map((c) => c.args), [
    [8, 0x44440, 0, 1, 2, 3, 4],
    [8, 0x444440, 0, 1, 2, 3, 4, 5],
  ]);
  const arg = {};
  env.__ksV8BoaCache.set(arg, 9);
  state.fns.callS4 = () => {
    state.memory[V8_META_IDX] = 10;
    return NaN;
  };
  state.fns.callVar = (_handle, _receiver, args) => args[0];
  assert.equal(call.c4(8, undefined, arg, 2, 3, 4), arg);
  assert.deepEqual(state.calls.slice(-2).map((c) => c.name), ["callS4", "callVar"]);
});

function writePrehydrateHeader(state, count, handle) {
  const lo = handle >>> 0;
  const hi = handle === lo ? 0 : (handle - lo) / U32;
  state.memory[PREHYDRATE_IDX] = count;
  state.memory[PREHYDRATE_IDX + 1] = lo;
  state.memory[PREHYDRATE_IDX + 2] = hi;
  state.memory[PREHYDRATE_IDX + 3] = 0;
}

function writePrehydrateEntry(state, index, entry) {
  const base = PREHYDRATE_IDX + 4 + index * 4;
  state.memory[base] = entry.boaKeyId;
  state.memory[base + 1] =
    entry.tag | (entry.writable ? 16 : 0) | (entry.enum_cfg ? 32 : 0);
  state.memory[base + 2] = (entry.w2 ?? 0) >>> 0;
  state.memory[base + 3] = (entry.w3 ?? 0) >>> 0;
}

test("prehydrate hydrates plain values at the current lease epoch", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 2 * U32 + 11;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(3, "id");
  env.__ks_v8_key_set(4, "kind");
  env.__ks_v8_key_set(5, "flag");
  env.__ks_v8_key_set(6, "missing");
  const idKey = internKeyId(env, "id");
  const kindKey = internKeyId(env, "kind");
  const flagKey = internKeyId(env, "flag");
  env.__ks_v8_str_set(9, "tick");
  writePrehydrateHeader(state, 5, handle);
  const bits = f64Words(42);
  writePrehydrateEntry(state, 0, { boaKeyId: 3, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  writePrehydrateEntry(state, 1, { boaKeyId: 4, tag: 5, writable: false, w2: 9 });
  writePrehydrateEntry(state, 2, { boaKeyId: 5, tag: 1, writable: true });
  writePrehydrateEntry(state, 3, { boaKeyId: 6, tag: 0, writable: true });
  writePrehydrateEntry(state, 4, { boaKeyId: 99, tag: 0, writable: true });
  const epoch = state.memory[LEASE_EPOCH_IDX];
  env.__ksMaybeApplyPrehydrate();
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
  const lease = env.__ksBoaLease.get(handle);
  assert.ok(lease);
  assert.equal(lease.epoch, epoch);
  assert.equal(lease.count, 4);
  assert.equal(lease.vals[idKey], 42);
  assert.equal(lease.flags[idKey], 5);
  assert.equal(lease.vals[kindKey], "tick");
  assert.equal(lease.flags[kindKey], 1);
  assert.equal(lease.vals[flagKey], null);
  assert.equal(lease.flags[flagKey], 5);
  const missingKey = env.__ksKeyIdObj.missing;
  assert.ok(missingKey > 0);
  assert.equal(lease.vals[missingKey], undefined);
  assert.equal(lease.flags[missingKey], 5);
  assert.equal(state.memory[LEASE_STATE_IDX] & 2, 2);
  state.fns.shimGetId = () => {
    throw new Error("lease should answer without a crossing");
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "id", undefined), 42);
  assert.equal(env.__ksBridgeTrapGet(shell, "kind", undefined), "tick");
  assert.equal(env.__ksBridgeTrapGet(shell, "flag", undefined), null);

  writePrehydrateHeader(state, 1, handle);
  writePrehydrateEntry(state, 0, { boaKeyId: 5, tag: 3, writable: false });
  env.__ks_v8_mirror_set(0, () =>
    env.__ksBridgeTrapGet(shell, "flag", undefined) === true ? 7 : 0,
  );
  assert.equal(env.__ks_v8_call_s1(0, 0, 0, 0), 7);
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
});

test("prehydrate resets stale leases and epoch changes invalidate it", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 17;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(2, "value");
  const keyId = internKeyId(env, "value");
  writePrehydrateHeader(state, 1, handle);
  writePrehydrateEntry(state, 0, { boaKeyId: 2, tag: 4, writable: true, w2: f64Words(1)[0], w3: f64Words(1)[1] });
  env.__ksMaybeApplyPrehydrate();
  assert.equal(env.__ksBridgeTrapGet(shell, "value", undefined), 1);
  state.memory[LEASE_EPOCH_IDX] = (state.memory[LEASE_EPOCH_IDX] + 1) >>> 0;
  let crossings = 0;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 99;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "value", undefined), 99);
  assert.equal(crossings, 1);
  assert.equal(env.__ksBoaLease.get(handle).epoch, state.memory[LEASE_EPOCH_IDX]);

  writePrehydrateHeader(state, 1, handle);
  const bits = f64Words(7);
  writePrehydrateEntry(state, 0, { boaKeyId: 2, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.epoch, state.memory[LEASE_EPOCH_IDX]);
  assert.equal(lease.vals[keyId], 7);
  assert.equal(lease.flags[keyId], 5);
});

test("prehydrate dirty mutation writes back through the lease", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 18;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(2, "count");
  const keyId = internKeyId(env, "count");
  writePrehydrateHeader(state, 1, handle);
  const bits = f64Words(1);
  writePrehydrateEntry(state, 0, { boaKeyId: 2, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 6, undefined), true);
  assert.equal(state.calls.length, 0);
  assert.equal(env.__ksBoaLease.get(handle).dirty[keyId], 6);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
  state.fns.shimSetId = () => 1;
  env.__ksFlushDirtyLeases();
  assert.deepEqual(state.calls.map((call) => call.name), ["shimSetId"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 6]);
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  assert.equal(env.__ksBoaLease.get(handle).dirty, null);
});

test("prehydrate clears its count before applying for re-entrancy", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 19;
  env.__ks_v8_key_set(2, "value");
  const keyId = internKeyId(env, "value");
  writePrehydrateHeader(state, 1, handle);
  const bits = f64Words(3);
  writePrehydrateEntry(state, 0, { boaKeyId: 2, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  const backing = state.memory;
  let nested = 0;
  state.memory = new Proxy(backing, {
    set(target, prop, value) {
      const ok = Reflect.set(target, prop, value);
      if (Number(prop) === PREHYDRATE_IDX && value === 0 && nested === 0) {
        nested += 1;
        env.__ksApplyPrehydrate(PREHYDRATE_IDX);
      }
      return ok;
    },
  });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  state.memory = backing;
  assert.equal(nested, 1);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.vals[keyId], 3);
  assert.equal(lease.count, 1);
});

test("prehydrate enum_cfg flags serve descriptors and fall back without them", () => {
  const { env, state } = loadBridgePreamble();
  let gopdCalls = 0;
  state.fns.shimGopd = () => {
    gopdCalls += 1;
    return { value: 5, writable: false, enumerable: false, configurable: false };
  };

  const handle = 70;
  const shell = targetForHandle(env, handle);
  env.__ksAttachShellLease(shell, handle, undefined);
  env.__ks_v8_key_set(2, "enumerable");
  const enumKey = internKeyId(env, "enumerable");
  writePrehydrateHeader(state, 1, handle);
  const enumBits = f64Words(42);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 2,
    tag: 4,
    writable: true,
    enum_cfg: true,
    w2: enumBits[0],
    w3: enumBits[1],
  });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.flags[enumKey], 1 | 4 | 56);
  const enumDesc = env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "enumerable");
  assert.equal(enumDesc.value, 42);
  assert.equal(enumDesc.writable, true);
  assert.equal(enumDesc.enumerable, true);
  assert.equal(enumDesc.configurable, true);
  assert.equal(gopdCalls, 0);

  const hiddenHandle = 71;
  const hiddenShell = targetForHandle(env, hiddenHandle);
  env.__ksAttachShellLease(hiddenShell, hiddenHandle, undefined);
  env.__ks_v8_key_set(3, "hidden");
  const hiddenKey = internKeyId(env, "hidden");
  writePrehydrateHeader(state, 1, hiddenHandle);
  const hiddenBits = f64Words(7);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 3,
    tag: 4,
    writable: false,
    enum_cfg: false,
    w2: hiddenBits[0],
    w3: hiddenBits[1],
  });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  const hiddenLease = env.__ksBoaLease.get(hiddenHandle);
  assert.equal(hiddenLease.flags[hiddenKey], 1);
  const hiddenDesc = env.__ksBridgeTrapGetOwnPropertyDescriptor(hiddenShell, "hidden");
  assert.equal(hiddenDesc.value, 5);
  assert.equal(gopdCalls, 1);

  const freshHandle = 72;
  const freshShell = targetForHandle(env, freshHandle);
  env.__ksAttachShellLease(freshShell, freshHandle, undefined);
  env.__ks_v8_key_set(4, "fresh");
  assert.equal(env.__ksKeyIdObj.fresh, undefined);
  writePrehydrateHeader(state, 1, freshHandle);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 4,
    tag: 6,
    writable: true,
    enum_cfg: true,
    w2: 13,
  });
  env.__ksApplyPrehydrate(PREHYDRATE_IDX);
  const freshKey = env.__ksKeyIdObj.fresh;
  assert.equal(typeof freshKey, "number");
  const freshLease = env.__ksBoaLease.get(freshHandle);
  assert.equal(freshLease.vals[freshKey], 13);
  assert.equal(freshLease.flags[freshKey], 1 | 4 | 56);
  const freshDesc = env.__ksBridgeTrapGetOwnPropertyDescriptor(freshShell, "fresh");
  assert.equal(freshDesc.value, 13);
  assert.equal(gopdCalls, 1);
});

test("ownKeys applies prehydrate and clears stale prehydrate buffers", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 80;
  const shell = targetForHandle(env, handle);
  env.__ksAttachShellLease(shell, handle, undefined);
  env.__ks_v8_key_set(2, "value");
  const keyId = internKeyId(env, "value");
  state.fns.shimOwnKeys = () => ["value"];
  writePrehydrateHeader(state, 1, handle);
  const bits = f64Words(9);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 2,
    tag: 4,
    writable: true,
    enum_cfg: true,
    w2: bits[0],
    w3: bits[1],
  });
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["value"]);
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
  const lease = env.__ksBoaLease.get(handle);
  assert.ok(lease);
  assert.deepEqual(lease.keys, ["value"]);
  assert.equal(lease.vals[keyId], 9);
  assert.equal(lease.flags[keyId], 1 | 4 | 56);

  const staleHandle = 81;
  const staleShell = targetForHandle(env, staleHandle);
  env.__ks_v8_key_set(3, "stale");
  internKeyId(env, "stale");
  state.fns.shimOwnKeys = () => {
    state.memory[LEASE_EPOCH_IDX] = (state.memory[LEASE_EPOCH_IDX] + 1) >>> 0;
    return ["stale"];
  };
  writePrehydrateHeader(state, 1, staleHandle);
  const staleBits = f64Words(5);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 3,
    tag: 4,
    writable: true,
    enum_cfg: true,
    w2: staleBits[0],
    w3: staleBits[1],
  });
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(staleShell), ["stale"]);
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
  assert.equal(env.__ksBoaLease.get(staleHandle), undefined);

  const locked = Object.preventExtensions({});
  env.__ksTargetHandles.set(locked, 82);
  state.fns.shimOwnKeys = () => ["locked"];
  writePrehydrateHeader(state, 1, 82);
  writePrehydrateEntry(state, 0, {
    boaKeyId: 3,
    tag: 4,
    writable: true,
    enum_cfg: true,
    w2: staleBits[0],
    w3: staleBits[1],
  });
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(locked), ["locked"]);
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
});

test("inline call dispatch fast paths pass numeric tags and dirty fallback", () => {
  const { env, state } = loadBridgePreamble();
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  const results = [];
  state.fns.callS0 = (_h, tags, thisNum) => {
    results.push(["c0", tags, thisNum]);
    return 7;
  };
  state.fns.callS1 = (_h, tags, thisNum, a0) => {
    results.push(["c1", tags, thisNum, a0]);
    return 11;
  };
  state.fns.callS2 = (_h, tags, thisNum, a0, a1) => {
    results.push(["c2", tags, thisNum, a0, a1]);
    return 13;
  };
  state.fns.callS3 = (_h, tags, thisNum, a0, a1, a2) => {
    results.push(["c3", tags, thisNum, a0, a1, a2]);
    return 17;
  };
  state.calls.length = 0;
  assert.equal(callDispatch.c0(5, undefined), 7);
  assert.equal(callDispatch.c1(5, undefined, 3), 11);
  assert.equal(callDispatch.c2(5, undefined, 3, 4), 13);
  assert.equal(callDispatch.c3(5, undefined, 3, 4, 5), 17);
  assert.deepEqual(results, [
    ["c0", 0, 0],
    ["c1", 64, 0, 3],
    ["c2", 1088, 0, 3, 4],
    ["c3", 17472, 0, 3, 4, 5],
  ]);
  assert.deepEqual(
    state.calls.map((call) => call.name),
    ["callS0", "callS1", "callS2", "callS3"],
  );
  state.fns.callS0 = () => {
    writeMeta(state, V8_META_IDX, 0, 0);
    return Number.NaN;
  };
  assert.equal(callDispatch.c0(5, undefined), undefined);
  state.fns.callS1 = () => {
    writeMeta(state, V8_META_IDX, 4, 0);
    return Number.NaN;
  };
  assert.ok(Number.isNaN(callDispatch.c1(5, undefined, 3)));
  env.__ks_v8_str_set(5, "ret");
  state.fns.callS2 = () => {
    writeMeta(state, V8_META_IDX, 9, 5);
    return Number.NaN;
  };
  assert.equal(callDispatch.c2(5, undefined, 3, 4), "ret");

  const shell = targetForHandle(env, 12);
  internKeyId(env, "count");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "count", undefined), 1);
  assert.equal(env.__ksBridgeTrapSet(shell, "count", 6, undefined), true);
  state.fns.shimSetId = () => 1;
  state.fns.callS1 = () => 9;
  state.calls.length = 0;
  assert.equal(callDispatch.c1(5, undefined, 3), 9);
  assert.deepEqual(
    state.calls.map((call) => call.name),
    ["shimSetId", "callS1"],
  );
  assert.equal(state.calls[1].args[1], 64);
  assert.equal(state.calls[1].args[3], 3);
});

test("method call helpers use direct keyed loads and report getter and non-function errors", () => {
  const { env, state } = loadBridgePreamble();
  const receiver = {};
  Object.defineProperty(receiver, "thrower", {
    get() {
      throw new Error("getter boom");
    },
  });
  env.__ks_v8_mirror_set(0, receiver);
  env.__ks_v8_key_set(1, "thrower");
  for (const call of [
    () => env.__ks_v8_call_method0(0, 1),
    () => env.__ks_v8_call_method_s1(0, 1, 0, 0),
    () => env.__ks_v8_call_method_s2(0, 1, 0, 0, 0),
    () => env.__ks_v8_call_method_s3(0, 1, 0, 0, 0, 0),
  ]) {
    const r = call();
    assert.ok(Number.isNaN(r));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 15, gen: 0, handle: 0 });
    assert.equal(env.__ks_host_take_val().message, "getter boom");
  }
  env.__ks_v8_mirror_set(1, { value: 5 });
  env.__ks_v8_key_set(2, "value");
  for (const call of [
    () => env.__ks_v8_call_method1(1, 2, 0, 0, undefined),
    () => env.__ks_v8_call_method_s1(1, 2, 0, 0),
    () => env.__ks_v8_call_method_s2(1, 2, 0, 0, 0),
    () => env.__ks_v8_call_method_s3(1, 2, 0, 0, 0, 0),
  ]) {
    assert.ok(Number.isNaN(call()));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 14, gen: 0, handle: 0 });
  }
  const savedReflectGet = Reflect.get;
  try {
    Reflect.get = () => {
      throw new Error("patched Reflect.get");
    };
    env.__ks_v8_mirror_set(2, {
      base: 5,
      m(a, b, c) {
        return (this.base ?? 0) + (a ?? 0) + (b ?? 0) + (c ?? 0);
      },
    });
    env.__ks_v8_key_set(3, "m");
    assert.equal(env.__ks_v8_call_method_s1(2, 3, 4, 2), 7);
    assert.equal(env.__ks_v8_call_method_s2(2, 3, 4 | (4 << 4), 2, 3), 10);
    assert.equal(env.__ks_v8_call_method_s3(2, 3, 4 | (4 << 4) | (4 << 8), 2, 3, 4), 14);
  } finally {
    Reflect.get = savedReflectGet;
  }
});

test("negative lease flags classify accessors, proxies and non-plain targets", () => {
  const { env, state } = loadBridgePreamble();
  let getterCalls = 0;
  const accessor = {};
  Object.defineProperty(accessor, "next", {
    enumerable: true,
    get() {
      getterCalls += 1;
      return 10 + getterCalls;
    },
  });
  env.__ks_v8_mirror_set(0, accessor);
  env.__ks_v8_key_set(1, "next");
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 0), 0);
  assert.equal(getterCalls, 0);
  assert.equal(readLeaseFlags(state), 0);
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 1), 11);
  assert.equal(getterCalls, 1);
  assert.equal(readLeaseFlags(state), 16 | 64);
  assert.equal(env.__ks_v8_get_id_direct(0, 1), 12);
  assert.equal(getterCalls, 2);

  env.__ks_v8_mirror_set(1, { a: 1 });
  env.__ks_v8_key_set(2, "missing");
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(1, 2, 1)));
  assert.equal(readLeaseFlags(state), 16 | 64);

  const fnObj = { f() {} };
  env.__ks_v8_mirror_set(2, fnObj);
  env.__ks_v8_key_set(3, "f");
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(2, 3, 1)));
  assert.equal(env.__ks_host_take_val(), fnObj.f);
  assert.equal(readLeaseFlags(state), 16);

  const proto = {};
  Object.defineProperty(proto, "tag", {
    get() {
      return "x";
    },
  });
  const el = Object.create(proto);
  env.__ks_v8_mirror_set(3, el);
  env.__ks_v8_key_set(4, "tag");
  assert.equal(env.__ks_v8_get_id_lease(3, 4, 0), 0);
  assert.equal(readLeaseFlags(state), 0);
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(3, 4, 1)));
  assert.equal(env.__ks_host_take_val(), "x");
  assert.equal(readLeaseFlags(state), 16 | 64);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(
    { a: 1 },
    {
      get(t, k) {
        trapCalls += 1;
        return t[k] + trapCalls;
      },
    },
  );
  env.__ks_v8_mirror_set(4, proxy);
  env.__ks_v8_key_set(5, "a");
  assert.equal(env.__ks_v8_get_id_lease(4, 5, 1), 2);
  assert.equal(readLeaseFlags(state), 16 | 32);
  assert.equal(env.__ks_v8_get_id_lease(4, 5, 1), 3);
  assert.equal(trapCalls, 2);

  const thrower = {};
  Object.defineProperty(thrower, "bad", {
    get() {
      throw new Error("boom");
    },
  });
  env.__ks_v8_mirror_set(5, thrower);
  env.__ks_v8_key_set(6, "bad");
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(5, 6, 1)));
  assert.equal(readLeaseFlags(state), 16 | 64);
  assert.equal(env.__ks_host_take_val().message, "boom");
});

test("typed array length leases are virtual and reject mutated shapes", () => {
  const { env, state } = loadBridgePreamble();
  const ta = new Float32Array(16);
  env.__ks_v8_mirror_set(0, ta);
  env.__ks_v8_key_set(1, "length");
  env.__ks_v8_key_set(2, "byteLength");
  env.__ks_v8_key_set(3, "byteOffset");
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 0), 16);
  assert.equal(readLeaseFlags(state), 1 | 128);
  assert.equal(env.__ks_v8_get_id_lease(0, 2, 0), 64);
  assert.equal(env.__ks_v8_get_id_lease(0, 3, 0), 0);
  assert.equal(readLeaseFlags(state), 1 | 128);

  const shadowed = new Float32Array(4);
  Object.defineProperty(shadowed, "length", { value: 99, configurable: true });
  env.__ks_v8_mirror_set(1, shadowed);
  assert.equal(env.__ks_v8_get_id_lease(1, 1, 0), 0);
  assert.equal(readLeaseFlags(state), 0);
  assert.equal(env.__ks_v8_get_id_lease(1, 1, 1), 99);
  assert.equal(readLeaseFlags(state), 16 | 32);

  class MyTA extends Float32Array {}
  const sub = new MyTA(4);
  env.__ks_v8_mirror_set(2, sub);
  assert.equal(env.__ks_v8_get_id_lease(2, 1, 0), 0);
  assert.equal(env.__ks_v8_get_id_lease(2, 1, 1), 4);
  assert.equal(readLeaseFlags(state), 16 | 32);

  const detachedBuf = new ArrayBuffer(16);
  const detached = new Float32Array(detachedBuf);
  structuredClone(detachedBuf, { transfer: [detachedBuf] });
  env.__ks_v8_mirror_set(3, detached);
  assert.equal(env.__ks_v8_get_id_lease(3, 1, 0), 0);
  assert.equal(env.__ks_v8_get_id_lease(3, 1, 1), 0);
  assert.equal(readLeaseFlags(state), 16 | 32);

  const resizable = new Float32Array(new ArrayBuffer(16, { maxByteLength: 32 }));
  env.__ks_v8_mirror_set(4, resizable);
  assert.equal(env.__ks_v8_get_id_lease(4, 1, 0), 0);
  assert.equal(env.__ks_v8_get_id_lease(4, 1, 1), 4);
  assert.equal(readLeaseFlags(state), 16 | 32);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(ta, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
  });
  env.__ks_v8_mirror_set(5, proxy);
  assert.equal(env.__ks_v8_get_id_lease(5, 1, 1), 16);
  assert.equal(trapCalls, 1);
  assert.equal(readLeaseFlags(state), 16 | 32);

  const arr = new Array(6).fill(1);
  env.__ks_v8_mirror_set(6, arr);
  assert.equal(env.__ks_v8_get_id_lease(6, 1, 0), 6);
  assert.equal(readLeaseFlags(state), 1 | 128);
  class SubArr extends Array {}
  env.__ks_v8_mirror_set(8, new SubArr(6));
  assert.equal(env.__ks_v8_get_id_lease(8, 1, 0), 0);
  assert.equal(env.__ks_v8_get_id_lease(8, 1, 1), 6);
  assert.equal(readLeaseFlags(state), 16 | 32);

  const savedProtoLength = Object.getOwnPropertyDescriptor(Float32Array.prototype, "length");
  Object.defineProperty(Float32Array.prototype, "length", { value: 77, configurable: true });
  try {
    env.__ks_v8_mirror_set(7, new Float32Array(4));
    assert.equal(env.__ks_v8_get_id_lease(7, 1, 0), 0);
  } finally {
    if (savedProtoLength) {
      Object.defineProperty(Float32Array.prototype, "length", savedProtoLength);
    } else {
      delete Float32Array.prototype.length;
    }
  }
});

test("v8-to-boa traps lease ownKeys, descriptors, has and prototypes", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 50;
  const shell = targetForHandle(env, handle);
  state.fns.shimOwnKeys = () => ["a", "b"];
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["a", "b"]);
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["a", "b"]);
  assert.equal(state.calls.filter((c) => c.name === "shimOwnKeys").length, 1);
  assert.equal(state.memory[LEASE_STATE_IDX] & 2, 2);

  env.__ks_boa_lease_flush();
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["a", "b"]);
  assert.equal(state.calls.filter((c) => c.name === "shimOwnKeys").length, 1);
  const locked = Object.preventExtensions({});
  env.__ksTargetHandles.set(locked, 51);
  state.calls.length = 0;
  env.__ksBridgeTrapOwnKeys(locked);
  env.__ksBridgeTrapOwnKeys(locked);
  assert.equal(state.calls.filter((c) => c.name === "shimOwnKeys").length, 2);

  const propKey = internKeyId(env, "prop");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 5;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", undefined), 5);
  assert.equal(env.__ksBoaLease.get(handle).flags[propKey], 61);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapHas(shell, "prop"), true);
  assert.deepEqual(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop"), {
    value: 5,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  assert.equal(state.calls.length, 0);

  state.fns.shimGet = () => {
    setLeaseFlags(state, 1 | 16);
    return 5;
  };
  env.__ksBridgeTrapGet(shell, "readonly", undefined);
  state.fns.shimGopd = () => ({
    value: 5,
    writable: false,
    enumerable: false,
    configurable: false,
  });
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "readonly"), {
    value: 5,
    writable: false,
    enumerable: false,
    configurable: false,
  });
  assert.equal(state.calls.filter((c) => c.name === "shimGopd").length, 1);

  const goldKey = internKeyId(env, "gold");
  state.fns.shimGopd = () => ({
    value: 7,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "gold"), {
    value: 7,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  const goldLease = env.__ksBoaLease.get(handle);
  assert.equal(goldLease.flags[goldKey], 61);
  assert.equal(goldLease.vals[goldKey], 7);
  assert.equal(env.__ksBridgeTrapGet(shell, "gold", undefined), 7);
  assert.equal(env.__ksBridgeTrapHas(shell, "gold"), true);
  assert.deepEqual(
    state.calls.map((c) => c.name),
    ["shimGopd"],
  );

  state.fns.shimGopd = () => ({
    value: { obj: true },
    writable: true,
    enumerable: true,
    configurable: true,
  });
  env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "objval");
  assert.equal(env.__ksBoaLease.get(handle).flags[internKeyId(env, "objval")], undefined);
  state.fns.shimGopd = () => ({
    get() {},
    set: undefined,
    enumerable: true,
    configurable: true,
  });
  env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "acc");
  assert.equal(env.__ksBoaLease.get(handle).flags[internKeyId(env, "acc")], undefined);

  const proto = { proto: true };
  state.fns.shimGetProto = () => {
    setLeaseFlags(state, 128);
    return proto;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), proto);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), proto);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
  env.__ks_boa_lease_flush();
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), proto);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
  const nullShell = targetForHandle(env, 52);
  state.fns.shimGetProto = () => {
    setLeaseFlags(state, 128);
    return null;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(nullShell), null);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(nullShell), null);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
});

test("prototype leases do not cache results when Boa may run a getter or proxy", () => {
  const { env, state } = loadBridgePreamble();
  const shell = targetForHandle(env, 64);
  const a = {};
  const b = {};
  let calls = 0;
  state.fns.shimGetProto = () => {
    setLeaseFlags(state, 0);
    return calls++ === 0 ? a : b;
  };
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), a);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), b);
  assert.equal(calls, 2);
});

test("negative has leases expire on mutations and require a safe-chain signal", () => {
  const { env, state } = loadBridgePreamble();
  const shell = targetForHandle(env, 63);
  let present = false;
  let safe = true;
  state.fns.shimHas = () => {
    setLeaseFlags(state, safe ? 64 : 0);
    return present;
  };
  assert.equal(env.__ksBridgeTrapHas(shell, "missing"), false);
  assert.equal(env.__ksBridgeTrapHas(shell, "missing"), false);
  assert.equal(state.calls.filter((c) => c.name === "shimHas").length, 1);
  present = true;
  state.memory[LEASE_EPOCH_IDX]++;
  assert.equal(env.__ksBridgeTrapHas(shell, "missing"), true);
  present = false;
  assert.equal(env.__ksBridgeTrapHas(shell, "other"), false);
  env.__ksBridgeTrapSet(shell, "other", 5, shell);
  present = true;
  assert.equal(env.__ksBridgeTrapHas(shell, "other"), true);

  safe = false;
  present = false;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapHas(shell, "unsafe"), false);
  assert.equal(env.__ksBridgeTrapHas(shell, "unsafe"), false);
  assert.equal(state.calls.filter((c) => c.name === "shimHas").length, 2);
});

test("v8-to-boa index leases defer scalar writes and preserve flags", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 60;
  const shell = targetForHandle(env, handle);
  state.fns.shimGet = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 3;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 3);
  const keyId = internKeyId(env, "0");
  assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexSnapshot", "shimGet"]);
  assert.equal(env.__ksBoaLease.get(handle).flags[keyId], 61);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 3);
  assert.equal(env.__ksBridgeTrapSet(shell, "0", 4, undefined), true);
  assert.equal(env.__ksBoaLease.get(handle).vals[keyId], 4);
  assert.equal(env.__ksBoaLease.get(handle).flags[keyId], 61);
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 4);
  assert.equal(state.calls.length, 0);
  state.fns.shimSetId = () => 1;
  env.__ks_boa_lease_flush();
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId"]);
  assert.deepEqual(state.calls[0].args, [handle, keyId, 4, 4]);
  assert.equal(env.__ksBoaLease.get(handle).dirty, null);

  state.fns.shimGet = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 8;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), 8);
  state.fns.shimSet = () => true;
  assert.equal(env.__ksBridgeTrapSet(shell, "1", "str", undefined), true);
  assert.deepEqual(
    state.calls.map((c) => c.name),
    ["shimIndexSnapshot", "shimGet", "shimSet"],
  );
  assert.equal(env.__ksDirtyLeases.size, 0);

  internKeyId(env, "2");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 9;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "2", undefined), 9);
  state.calls.length = 0;
  state.fns.shimSetId = () => 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "2", 10, undefined), false);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId"]);
});

test("direct Boa-to-V8 has, delete, prototype and set helpers report jsRan", () => {
  const { env, state } = loadBridgePreamble();
  const obj = { a: 1 };
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "missing");
  assert.equal(env.__ks_v8_has_id(0, 1), 1);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 0);
  assert.equal(env.__ks_v8_has_id(0, 2), 0);
  assert.equal(env.__ks_v8_del_id(0, 1), 1);
  assert.equal(obj.a, undefined);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 0);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(
    { a: 7 },
    {
      has(t, k) {
        trapCalls += 1;
        return k in t;
      },
      getPrototypeOf(t) {
        trapCalls += 1;
        return Reflect.getPrototypeOf(t);
      },
    },
  );
  env.__ks_v8_mirror_set(1, proxy);
  assert.equal(env.__ks_v8_has_id(1, 1), 1);
  assert.equal(trapCalls, 1);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
  assert.ok(Number.isNaN(env.__ks_v8_get_proto(1)));
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
  assert.equal(env.__ks_host_take_val(), Object.prototype);
  assert.equal(trapCalls, 2);
  assert.ok(Number.isNaN(env.__ks_v8_get_proto(1)));
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
  assert.equal(env.__ks_host_take_val(), Object.prototype);
  assert.equal(trapCalls, 3);

  env.__ks_v8_mirror_set(2, {});
  assert.ok(Number.isNaN(env.__ks_v8_get_proto(2)));
  assert.equal(state.memory[LEASE_FLAGS_IDX], 0);
  assert.equal(env.__ks_host_take_val(), Object.prototype);
  assert.equal(readMeta(state, HOST_META_IDX).tag, 9);
  const bare = Object.create(null);
  env.__ks_v8_mirror_set(3, bare);
  assert.ok(Number.isNaN(env.__ks_v8_get_proto(3)));
  assert.equal(readMeta(state, HOST_META_IDX).tag, 1);
  assert.equal(env.__ks_host_take_val(), undefined);

  const setObj = { x: 1 };
  env.__ks_v8_mirror_set(4, setObj);
  env.__ks_v8_key_set(3, "x");
  assert.equal(env.__ks_v8_set_id(4, 3, 4, 2), 1);
  assert.equal(setObj.x, 2);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 0);
  const acc = {};
  let setSeen = 0;
  Object.defineProperty(acc, "x", {
    configurable: true,
    set(v) {
      setSeen = v;
    },
  });
  env.__ks_v8_mirror_set(5, acc);
  assert.equal(env.__ks_v8_set_id(5, 3, 4, 5), 1);
  assert.equal(setSeen, 5);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 1);

  env.__ks_v8_key_set(4, "__ks_test_inherited_setter__");
  Object.defineProperty(Object.prototype, "__ks_test_inherited_setter__", {
    configurable: true,
    set(v) {
      setSeen = v;
    },
  });
  try {
    assert.equal(env.__ks_v8_set_id(4, 4, 4, 11), 1);
    assert.equal(setSeen, 11);
    assert.equal(state.memory[LEASE_FLAGS_IDX], 1);
    assert.equal(env.__ks_v8_set_id(3, 4, 4, 12), 1);
    assert.equal(bare.__ks_test_inherited_setter__, 12);
    assert.equal(state.memory[LEASE_FLAGS_IDX], 0);
  } finally {
    delete Object.prototype.__ks_test_inherited_setter__;
  }
});

test("writeback helpers and caps enforce dense numeric views", () => {
  const { env, state } = loadBridgePreamble();
  const f32 = new Float32Array(4);
  env.__ks_v8_mirror_set(0, f32);
  [1.5, 2.25, 3.75, -4].forEach((v, i) => writeScratchF64(state, i, v));
  assert.equal(env.__ks_v8_ta_writeback(0, 4), 1);
  assert.deepEqual([...f32], [1.5, 2.25, 3.75, -4]);
  const detachedBuf = new ArrayBuffer(16);
  const detached = new Float32Array(detachedBuf);
  structuredClone(detachedBuf, { transfer: [detachedBuf] });
  env.__ks_v8_mirror_set(1, detached);
  assert.equal(env.__ks_v8_ta_writeback(1, 4), 0);

  const arr = [0, 0, 0];
  env.__ks_v8_mirror_set(2, arr);
  let setterHits = 0;
  Object.defineProperty(Array.prototype, "1", {
    configurable: true,
    set() {
      setterHits += 1;
    },
  });
  try {
    writeScratchF64(state, 0, 5);
    writeScratchF64(state, 1, 6);
    writeScratchF64(state, 2, 7);
    assert.equal(env.__ks_v8_arr_writeback(2, 3), 1);
    assert.deepEqual([...arr], [5, 6, 7]);
    assert.equal(setterHits, 0);
  } finally {
    delete Array.prototype[1];
  }

  const resizable = new Float32Array(new ArrayBuffer(16, { maxByteLength: 32 }));
  env.__ks_v8_mirror_set(3, resizable);
  assert.equal(env.__ks_v8_index_snapshot(3), 0);
  const bigArray = new Array(129).fill(1);
  env.__ks_v8_mirror_set(4, bigArray);
  assert.equal(env.__ks_v8_index_snapshot(4), 0);
  const f64 = new Float64Array(129);
  env.__ks_v8_mirror_set(5, f64);
  assert.equal(env.__ks_v8_index_snapshot(5), 0);
  const maxF32 = new Float32Array(256);
  env.__ks_v8_mirror_set(6, maxF32);
  assert.equal(env.__ks_v8_index_snapshot(6), 1 | (256 << 8));
});

test("index snapshots reject post-mutation holes, accessors and object elements", () => {
  const { env } = loadBridgePreamble();
  const arr = [1, 2, 3];
  env.__ks_v8_mirror_set(0, arr);
  assert.equal(env.__ks_v8_index_snapshot(0), 10 | (3 << 8));
  delete arr[1];
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  Object.defineProperty(arr, 1, {
    enumerable: true,
    configurable: true,
    get() {
      return 2;
    },
  });
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  delete arr[1];
  arr[1] = {};
  assert.equal(env.__ks_v8_index_snapshot(0), 0);
  const frozen = Object.freeze([1, 2]);
  env.__ks_v8_mirror_set(1, frozen);
  assert.equal(env.__ks_v8_index_snapshot(1), 0);
});

test("clean dispatch paths preserve live leases", () => {
  const { env, state } = loadBridgePreamble();
  const [callDispatch, , methodDispatch] = env.__ks_bridge_tramp_shims();
  const handle = 70;
  const shell = targetForHandle(env, handle);
  internKeyId(env, "k");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "k", undefined), 1);
  state.calls.length = 0;
  state.fns.callS1 = () => 9;
  assert.equal(callDispatch.c1(handle, undefined, 3), 9);
  assert.deepEqual(
    state.calls.map((c) => c.name),
    ["callS1"],
  );
  state.calls.length = 0;
  state.fns.methodS1 = () => 4;
  assert.equal(methodDispatch.m1(handle, handle, undefined, 2), 4);
  assert.deepEqual(
    state.calls.map((c) => c.name),
    ["methodS1"],
  );
});

test("interned strings up to 256 units return cached host ids", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const text = "L".repeat(200) + "end";
  env.__ks_v8_mirror_set(0, { value: text });
  env.__ks_v8_key_set(1, "value");
  env.__ks_v8_str_set(7, text);
  assert.ok(Number.isNaN(env.__ks_v8_get_id(0, 1)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 13, gen: 0, handle: 7 });
  writeMeta(state, V8_META_IDX, 9, 7);
  assert.equal(env.__ksV8Ret(Number.NaN), text);
  assert.ok(Number.isNaN(env.__ksPackHostRet(text)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 13, gen: 0, handle: 7 });
});

test("long scratch strings reuse cached string views per memory buffer", () => {
  const RealU8 = globalThis.Uint8Array;
  let u8Count = 0;
  const CountingU8 = new Proxy(RealU8, {
    construct(target, args) {
      u8Count += 1;
      return Reflect.construct(target, args, target);
    },
  });
  let loaded;
  globalThis.Uint8Array = CountingU8;
  try {
    loaded = loadBridgePreamble({ ascii: true });
  } finally {
    globalThis.Uint8Array = RealU8;
  }
  const { env, state } = loaded;
  assert.equal(env.__ks_str_to_ascii_buf("seed"), 4);
  const ascii = "a".repeat(300);
  const writeAscii = () => {
    new Uint8Array(state.memory.buffer, state.stringOffset, ascii.length).set(
      Array.from(ascii, (c) => c.charCodeAt(0)),
    );
    writeMeta(state, V8_META_IDX, 13, (10 << 16) | ascii.length);
    assert.equal(env.__ksV8Ret(Number.NaN), ascii);
  };
  writeAscii();
  const afterAscii = u8Count;
  for (let i = 0; i < 4; i++) writeAscii();
  assert.equal(u8Count, afterAscii);
  const wide = "😀".repeat(150);
  const writeWide = () => {
    const units = new Uint16Array(state.memory.buffer, state.stringOffset, wide.length);
    for (let i = 0; i < wide.length; i++) units[i] = wide.charCodeAt(i);
    writeMeta(state, V8_META_IDX, 13, (9 << 16) | wide.length);
    assert.equal(env.__ksV8Ret(Number.NaN), wide);
  };
  writeWide();
  const afterWide = u8Count;
  for (let i = 0; i < 4; i++) writeWide();
  assert.equal(u8Count, afterWide);
  const grown = new Uint32Array(state.memory.length * 2);
  grown.set(state.memory);
  state.memory = grown;
  writeAscii();
  assert.ok(u8Count > afterWide);
  const refreshed = u8Count;
  writeAscii();
  assert.equal(u8Count, refreshed);
});

test("long raw UTF-16 scratch strings preserve lone surrogates", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const text = "\ud800".repeat(300);
  const units = new Uint16Array(state.memory.buffer, state.stringOffset, text.length);
  for (let i = 0; i < text.length; i++) units[i] = text.charCodeAt(i);
  writeMeta(state, V8_META_IDX, 13, (11 << 16) | text.length);
  assert.equal(env.__ksV8Ret(Number.NaN), text);
  const ptr = state.stringOffset + 2048;
  const raw = new Uint16Array(state.memory.buffer, ptr, text.length);
  for (let i = 0; i < text.length; i++) raw[i] = text.charCodeAt(i);
  let seen;
  const obj = {};
  env.__ks_v8_mirror_set(1, obj);
  env.__ks_v8_key_set(1, "value");
  Object.defineProperty(obj, "value", {
    configurable: true,
    set(v) {
      seen = v;
    },
  });
  assert.ok([0, 1].includes(env.__ks_v8_set_id_str_buf(1, 1, 0x8000 | text.length)));
  assert.equal(seen, text);
  assert.equal(env.__ks_v8_set_id_str_buf(1, 1, 0x8000 | text.length), 1);
  assert.ok(Number.isNaN(env.__ksPackHostRet(text)));
  assert.equal(readMeta(state, HOST_META_IDX).handle, 0x8000 | text.length);
  const out = new Uint16Array(state.memory.buffer, state.stringOffset, text.length);
  assert.equal(out[0], 0xd800);
  assert.equal(out[text.length - 1], 0xd800);
});

test("cached host objects bypass Promise and Array classification", () => {
  const realIsArray = Array.isArray;
  let isArrayCalls = 0;
  Array.isArray = (v) => {
    isArrayCalls += 1;
    return realIsArray(v);
  };
  let loaded;
  try {
    loaded = loadBridgePreamble();
  } finally {
    Array.isArray = realIsArray;
  }
  const { env, state } = loaded;
  env.__ks_bridge_set_intrinsic_protos(
    new WeakMap([
      [Object.prototype, 0],
      [Promise.prototype, 1],
    ]),
  );
  let traps = 0;
  const cached = new Proxy(
    {},
    {
      getPrototypeOf() {
        traps += 1;
        return Object.prototype;
      },
    },
  );
  env.__ksV8BoaCache.set(cached, 17);
  assert.ok(Number.isNaN(env.__ksPackHostRet(cached)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 17 });
  assert.equal(env.__ks_host_take_val(), cached);
  assert.equal(traps, 0);
  assert.equal(isArrayCalls, 0);
  const ourObj = {};
  env.__ksOurV8.set(ourObj, 23);
  assert.ok(Number.isNaN(env.__ksPackHostRet(ourObj)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 11, gen: 0, handle: 23 });
  assert.equal(isArrayCalls, 0);
  assert.ok(Number.isNaN(env.__ksPackHostRet([])));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 3 });
  assert.equal(isArrayCalls, 1);
});

test("Proxy instanceof Promise re-entry re-checks cached host objects", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_bridge_set_intrinsic_protos(
    new WeakMap([
      [Object.prototype, 0],
      [Promise.prototype, 1],
    ]),
  );
  let traps = 0;
  const cached = new Proxy(
    {},
    {
      getPrototypeOf() {
        traps += 1;
        env.__ksV8BoaCache.set(cached, 17);
        return Object.prototype;
      },
    },
  );
  assert.ok(Number.isNaN(env.__ksPackHostRet(cached)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 17 });
  assert.equal(env.__ks_host_take_val(), cached);
  assert.equal(traps, 1);
  const promiseProxy = new Proxy(
    {},
    {
      getPrototypeOf() {
        traps += 1;
        env.__ksPackHostRet({ nested: true });
        return Promise.prototype;
      },
    },
  );
  assert.ok(Number.isNaN(env.__ksPackHostRet(promiseProxy)));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 7, gen: 0, handle: 1 });
  assert.equal(env.__ks_host_take_val(), promiseProxy);
  assert.equal(traps, 2);
});

test("deferred string lease writes reuse interned ids", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const shell = targetForHandle(env, 33);
  const keyId = internKeyId(env, "text");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "text", undefined), 1);
  env.__ks_v8_str_set(9, "interned");
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "text", "interned", undefined), true);
  env.__ksFlushDirtyLeases();
  assert.deepEqual(state.calls.map((c) => c.name), ["setIdStrId"]);
  assert.deepEqual(state.calls[0].args, [33, keyId, 9]);
});

test("numeric index leases snapshot matching typed kind and flush in one bulk call", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 80;
  const shell = targetForHandle(env, handle);
  const initial = [0.1, 1e40, -1.5, 3.7];
  state.fns.shimIndexSnapshot = () => {
    for (let i = 0; i < initial.length; i++) writeLvIdxF64(state, i, initial[i]);
    return 1 | (initial.length << 8);
  };
  const flushes = [];
  state.fns.shimIndexFlush = (h, kind, len) => {
    const vals = [];
    for (let i = 0; i < len; i++) vals.push(readLvIdxF64(state, i));
    flushes.push([h, kind, len, vals]);
    return 1;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), Math.fround(0.1));
  const lease = env.__ksBoaLease.get(handle);
  assert.ok(lease.idxBuf instanceof Float32Array);
  assert.equal(lease.idxKind, 1);
  assert.equal(lease.idxLen, 4);
  assert.equal(lease.idxTried, true);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexSnapshot"]);
  assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), Math.fround(1e40));
  assert.equal(env.__ksBridgeTrapGet(shell, "2", undefined), -1.5);
  assert.equal(env.__ksBridgeTrapGet(shell, "3", undefined), Math.fround(3.7));
  assert.equal(state.calls.length, 1);
  assert.equal(env.__ksBridgeTrapSet(shell, "1", 0.1, undefined), true);
  assert.equal(env.__ksBridgeTrapSet(shell, "2", 0.1, undefined), true);
  assert.equal(env.__ksBridgeTrapSet(shell, "2", 0.2, undefined), true);
  assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), Math.fround(0.1));
  assert.equal(state.calls.length, 1);
  assert.equal(lease.idxDirty, true);
  assert.equal(env.__ksDirtyLeases.size, 1);
  const epoch = state.memory[LEASE_EPOCH_IDX];
  env.__ks_boa_lease_flush_dirty();
  assert.equal(flushes.length, 1);
  assert.deepEqual(flushes[0].slice(0, 3), [handle, 1, 4]);
  assert.deepEqual(flushes[0][3], [
    Math.fround(0.1),
    Math.fround(0.1),
    Math.fround(0.2),
    Math.fround(3.7),
  ]);
  assert.equal(state.memory[LEASE_EPOCH_IDX], epoch);
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  assert.equal(lease.idxDirty, false);
  assert.equal(env.__ksDirtyLeases.size, 0);
});

test("numeric index leases cover Int32, Uint8Clamped and dense Array reads and writes", () => {
  {
    const { env, state } = loadBridgePreamble();
    const shell = targetForHandle(env, 100);
    const values = [1, -2, 3];
    state.fns.shimIndexSnapshot = () => {
      values.forEach((v, i) => writeLvIdxF64(state, i, v));
      return 2 | (3 << 8);
    };
    const flushes = [];
    state.fns.shimIndexFlush = (h, k, l) => {
      flushes.push([h, k, l, Array.from({ length: l }, (_, i) => readLvIdxF64(state, i))]);
      return 1;
    };
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 1);
    const lease = env.__ksBoaLease.get(100);
    assert.ok(lease.idxBuf instanceof Int32Array);
    assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), -2);
    assert.equal(env.__ksBridgeTrapSet(shell, "1", -5.9, undefined), true);
    assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), -5);
    env.__ks_boa_lease_flush_dirty();
    assert.deepEqual(flushes, [[100, 2, 3, [1, -5, 3]]]);
  }
  {
    const { env, state } = loadBridgePreamble();
    const shell = targetForHandle(env, 101);
    const values = [0, 10, 20];
    state.fns.shimIndexSnapshot = () => {
      values.forEach((v, i) => writeLvIdxF64(state, i, v));
      return 9 | (3 << 8);
    };
    state.fns.shimIndexFlush = () => 1;
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 0);
    assert.ok(env.__ksBoaLease.get(101).idxBuf instanceof Uint8ClampedArray);
    assert.equal(env.__ksBridgeTrapSet(shell, "0", 300, undefined), true);
    assert.equal(env.__ksBridgeTrapSet(shell, "1", 1.5, undefined), true);
    assert.equal(env.__ksBridgeTrapSet(shell, "2", -1, undefined), true);
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 255);
    assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), 2);
    assert.equal(env.__ksBridgeTrapGet(shell, "2", undefined), 0);
  }
  {
    const { env, state } = loadBridgePreamble();
    const shell = targetForHandle(env, 102);
    const values = [1, 2, 3];
    state.fns.shimIndexSnapshot = () => {
      values.forEach((v, i) => writeLvIdxF64(state, i, v));
      return 10 | (3 << 8);
    };
    const flushes = [];
    state.fns.shimIndexFlush = (h, k, l) => {
      flushes.push([h, k, l, Array.from({ length: l }, (_, i) => readLvIdxF64(state, i))]);
      return 1;
    };
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 1);
    assert.equal(Array.isArray(env.__ksBoaLease.get(102).idxBuf), true);
    assert.equal(env.__ksBridgeTrapSet(shell, "1", 6, undefined), true);
    assert.equal(env.__ksBridgeTrapGet(shell, "1", undefined), 6);
    env.__ks_boa_lease_flush_dirty();
    assert.deepEqual(flushes, [[102, 10, 3, [1, 6, 3]]]);

    const shell2 = targetForHandle(env, 103);
    env.__ksBridgeTrapGet(shell2, "0", undefined);
    assert.equal(env.__ksBridgeTrapSet(shell2, "1", 7, undefined), true);
    state.calls.length = 0;
    state.fns.shimSet = () => true;
    assert.equal(env.__ksBridgeTrapSet(shell2, "2", "x", undefined), true);
    assert.equal(flushes.length, 2);
    assert.deepEqual(flushes[1], [103, 10, 3, [1, 7, 3]]);
    assert.equal(state.calls.at(-1).name, "shimSet");
    assert.equal(env.__ksBoaLease.get(103).idxKind, 0);
  }
});

test("numeric index leases fall back on OOB and detached targets after flushing", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 110;
  const shell = targetForHandle(env, handle);
  state.fns.shimIndexSnapshot = () => {
    writeLvIdxF64(state, 0, 1);
    writeLvIdxF64(state, 1, 2);
    return 1 | (2 << 8);
  };
  const flushes = [];
  state.fns.shimIndexFlush = (h, k, l) => {
    flushes.push([h, k, l]);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 1);
  assert.equal(env.__ksBridgeTrapSet(shell, "0", 3, undefined), true);
  state.fns.shimGet = () => {
    setLeaseFlags(state, 1 | 16);
    return 42;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "5", undefined), 42);
  assert.deepEqual(flushes, [[handle, 1, 2]]);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexFlush", "shimGet"]);
  assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 3);

  const shell2 = targetForHandle(env, 111);
  state.fns.shimIndexSnapshot = () => {
    writeLvIdxF64(state, 0, 4);
    writeLvIdxF64(state, 1, 5);
    return 1 | (2 << 8);
  };
  state.fns.shimIndexFlush = () => 1;
  assert.equal(env.__ksBridgeTrapGet(shell2, "0", undefined), 4);
  state.fns.shimSet = () => true;
  state.fns.shimSetId = () => 1;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell2, "5", 9, undefined), true);
  assert.equal(state.calls.at(-1).name, "shimSetId");
  assert.deepEqual(state.calls.at(-1).args, [111, env.__ksKeyIdObj["5"], 4, 9]);
  assert.equal(env.__ksBoaLease.get(111).idxKind, 0);

  const shell3 = targetForHandle(env, 112);
  state.fns.shimIndexSnapshot = () => 0;
  state.fns.shimGet = () => {
    setLeaseFlags(state, 1);
    return 7;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell3, "0", undefined), 7);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexSnapshot", "shimGet"]);
  assert.equal(env.__ksBoaLease.get(112).idxKind, 0);
});

test("Array.prototype numeric setters block arming dense Array index leases", () => {
  const { env, state } = loadBridgePreamble();
  const shell = targetForHandle(env, 120);
  state.fns.shimIndexSnapshot = () => {
    for (let i = 0; i < 4; i++) writeLvIdxF64(state, i, i + 1);
    return 10 | (4 << 8);
  };
  state.fns.shimGet = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 7;
  };
  let setterHits = 0;
  Object.defineProperty(Array.prototype, "3", {
    configurable: true,
    set() {
      setterHits += 1;
    },
  });
  try {
    state.calls.length = 0;
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 7);
    const lease = env.__ksBoaLease.get(120);
    assert.equal(lease.idxKind, 0);
    assert.equal(lease.idxTried, true);
    assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexSnapshot", "shimGet"]);
    state.calls.length = 0;
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 7);
    assert.equal(state.calls.length, 0);
    assert.equal(setterHits, 0);
    delete Array.prototype[3];
    env.__ks_boa_lease_flush();
    state.calls.length = 0;
    assert.equal(env.__ksBridgeTrapGet(shell, "0", undefined), 1);
    assert.equal(env.__ksBoaLease.get(120).idxKind, 10);
    assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexSnapshot"]);
    assert.equal(setterHits, 0);
  } finally {
    delete Array.prototype[3];
  }
});

test("clean ownKeys and gopd leases survive dirty index flushes", () => {
  const { env, state } = loadBridgePreamble();
  const objHandle = 130;
  const shell = targetForHandle(env, objHandle);
  internKeyId(env, "world");
  state.fns.shimOwnKeys = () => ["world"];
  state.fns.shimGopd = () => ({
    value: 5,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["world"]);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "world").value, 5);
  assert.equal(env.__ksBridgeTrapGet(shell, "world", undefined), 5);

  const idxHandle = 131;
  const idxShell = targetForHandle(env, idxHandle);
  state.fns.shimIndexSnapshot = () => {
    writeLvIdxF64(state, 0, 0.5);
    writeLvIdxF64(state, 1, 1.5);
    return 1 | (2 << 8);
  };
  const flushes = [];
  state.fns.shimIndexFlush = (h, k, l) => {
    flushes.push([h, k, l]);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapGet(idxShell, "0", undefined), 0.5);
  assert.equal(env.__ksBridgeTrapSet(idxShell, "1", 2.5, undefined), true);
  const epoch = state.memory[LEASE_EPOCH_IDX];
  state.calls.length = 0;
  env.__ks_boa_lease_flush_dirty();
  assert.deepEqual(state.calls.map((c) => c.name), ["shimIndexFlush"]);
  assert.deepEqual(flushes, [[idxHandle, 1, 2]]);
  assert.equal(state.memory[LEASE_EPOCH_IDX], epoch);
  assert.equal(state.memory[LEASE_STATE_IDX], 2);
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["world"]);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "world").value, 5);
  assert.equal(env.__ksBridgeTrapGet(shell, "world", undefined), 5);
  assert.equal(state.calls.length, 0);

  env.__ks_boa_lease_flush();
  assert.equal(state.memory[LEASE_STATE_IDX], 0);
  state.calls.length = 0;
  assert.deepEqual(env.__ksBridgeTrapOwnKeys(shell), ["world"]);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimOwnKeys"]);
});

test("direct negative-lease getter reads cross once without descriptor probes", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const savedGopd = Reflect.getOwnPropertyDescriptor;
  const savedProto = Reflect.getPrototypeOf;
  let probes = 0;
  Reflect.getOwnPropertyDescriptor = () => {
    probes += 1;
    throw new Error("direct getter must not probe descriptors");
  };
  Reflect.getPrototypeOf = () => {
    probes += 1;
    throw new Error("direct getter must not walk prototypes");
  };
  try {
    let calls = 0;
    const obj = {
      n: 4.5,
      get tag() {
        calls += 1;
        if (this !== obj) throw new TypeError("brand");
        return "DIV";
      },
    };
    const child = { cached: true };
    obj.child = child;
    env.__ks_v8_mirror_set(0, obj);
    env.__ks_v8_key_set(1, "n");
    env.__ks_v8_key_set(2, "tag");
    env.__ks_v8_key_set(3, "child");
    env.__ksV8BoaCache.set(child, 42);

    assert.equal(env.__ks_v8_get_id_direct(0, 1), 4.5);
    const tag = env.__ks_v8_get_id_direct(0, 2);
    assert.ok(Number.isNaN(tag));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 3 });
    assert.equal(env.__ks_host_take_val(), undefined);
    assert.equal(
      new TextDecoder().decode(new Uint8Array(state.memory.buffer, state.stringOffset, 3)),
      "DIV",
    );
    assert.ok(Number.isNaN(env.__ks_v8_get_id_direct(0, 2)));
    assert.equal(calls, 2);
    assert.ok(Number.isNaN(env.__ks_v8_get_id_direct(0, 3)));
    assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 10, gen: 0, handle: 42 });
    assert.equal(env.__ks_host_take_val(), child);
    assert.equal(probes, 0);
  } finally {
    Reflect.getOwnPropertyDescriptor = savedGopd;
    Reflect.getPrototypeOf = savedProto;
  }
});

test("counting Proxy traps fire once per direct getter read", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  let traps = 0;
  const target = { alpha: 3, beta: 5, label: "px" };
  const proxy = new env.__ksProxyWrapper(target, {
    get(t, key) {
      traps += 1;
      const v = t[key];
      return typeof v === "number" ? v + traps : v;
    },
  });
  env.__ks_v8_mirror_set(0, proxy);
  env.__ks_v8_key_set(1, "alpha");
  env.__ks_v8_key_set(2, "label");
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 1), 4);
  assert.equal(readLeaseFlags(state), 16 | 32);
  assert.equal(env.__ks_v8_get_id_lease(0, 1, 1), 5);
  assert.equal(traps, 2);
  const r = env.__ks_v8_get_id_direct(0, 2);
  assert.ok(Number.isNaN(r));
  assert.deepEqual(readMeta(state, HOST_META_IDX), { tag: 5, gen: 0, handle: 2 });
  assert.equal(
    new TextDecoder().decode(new Uint8Array(state.memory.buffer, state.stringOffset, 2)),
    "px",
  );
  assert.equal(traps, 3);
  env.__ks_v8_get_id_direct(0, 1);
  assert.equal(traps, 4);
});

test("V8 trap set routes numbers and strings through single dedicated exports", () => {
  let state;
  const seen = [];
  const rawWasm = {
    ks_bridge_shim_get_id: () => 0,
    ks_bridge_shim_set_id: () => 0,
    ks_bridge_set_id_str_id: () => 0,
    ks_bridge_set_id_str_buf: () => 0,
    ks_bridge_shim_set_num_id: (handle, keyId, num) => {
      seen.push(["num", handle, keyId, num]);
      return 1;
    },
    ks_bridge_shim_set_str_buf_id: (handle, keyId, flag) => {
      const len = flag & 0x7fff;
      const utf16 = (flag & 0x8000) !== 0;
      const ptr = state.stringOffset + 2048;
      const bytes = utf16
        ? Array.from(new Uint16Array(state.memory.buffer, ptr, len))
        : Array.from(new Uint8Array(state.memory.buffer, ptr, len));
      seen.push(["str", handle, keyId, flag, bytes]);
      return 1;
    },
  };
  const loaded = loadBridgePreamble({ ascii: true, rawWasm });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  const target = targetForHandle(env, 17);
  const nextKey = internKeyId(env, "next");
  const labelKey = internKeyId(env, "label");

  assert.equal(env.__ksBridgeTrapSet(target, "next", 42, undefined), true);
  assert.deepEqual(seen, [["num", 17, nextKey, 42]]);
  assert.equal(env.__ksBridgeTrapSet(target, "label", "iter-0", undefined), true);
  assert.deepEqual(seen.at(-1), ["str", 17, labelKey, 6, [105, 116, 101, 114, 45, 48]]);
  assert.equal(env.__ksBridgeTrapSet(target, "label", "é", undefined), true);
  assert.deepEqual(seen.at(-1), ["str", 17, labelKey, 0x8000 | 1, [0xe9]]);
  assert.equal(seen.length, 3);
  assert.deepEqual(state.calls, []);
});

test("V8->Boa getter and setter cross once for numbers and short strings", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const handle = 21;
  const shell = targetForHandle(env, handle);
  const nextKey = internKeyId(env, "next");
  const labelKey = internKeyId(env, "label");

  let calls = 0;
  let labelRaw = false;
  state.fns.shimGetId = (_handle, keyId) => {
    calls += 1;
    if (keyId === nextKey) return 7;
    if (labelRaw) {
      writeMeta(state, V8_META_IDX, 13, (11 << 16) | 1);
      new Uint16Array(state.memory.buffer, state.stringOffset, 1)[0] = 0xd800;
    } else {
      writeMeta(state, V8_META_IDX, 13, (10 << 16) | 2);
      new Uint8Array(state.memory.buffer, state.stringOffset, 2).set([118, 53]);
    }
    return Number.NaN;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "next", undefined), 7);
  assert.equal(env.__ksBridgeTrapGet(shell, "label", undefined), "v5");
  assert.equal(calls, 2);
  assert.deepEqual(state.calls.map((call) => call.name), ["shimGetId", "shimGetId"]);

  labelRaw = true;
  assert.equal(env.__ksBridgeTrapGet(shell, "label", undefined), "\ud800");
  assert.equal(calls, 3);

  const bind = targetForHandle(env, handle);
  state.fns.shimSetId = () => 1;
  state.fns.setIdStrBuf = () => 1;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(bind, "next", 9, undefined), true);
  assert.deepEqual(
    state.calls.map((call) => call.name),
    ["shimSetId"],
  );
  assert.deepEqual(state.calls[0].args, [handle, nextKey, 4, 9]);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(bind, "label", "v5", undefined), true);
  assert.deepEqual(
    state.calls.map((call) => call.name),
    ["setIdStrBuf"],
  );
  assert.equal(state.calls[0].args[0], handle);
  assert.equal(state.calls[0].args[1], labelKey);
  assert.equal(state.calls[0].args[2], 2);
});

test("accessor get on a Boa object invalidates a live positive lease", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 22;
  const shell = targetForHandle(env, handle);
  const dataKey = internKeyId(env, "data");
  const accessorKey = internKeyId(env, "getter");
  state.fns.shimGetId = (_handle, keyId) => {
    if (keyId === dataKey) {
      setLeaseFlags(state, 1);
      return 11;
    }
    setLeaseFlags(state, 0);
    return 12;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "data", undefined), 11);
  assert.equal(env.__ksBridgeTrapGet(shell, "data", undefined), 11);
  assert.equal(env.__ksBoaLease.get(handle).vals[dataKey], 11);
  const epoch = state.memory[LEASE_EPOCH_IDX];
  assert.equal(env.__ksBridgeTrapGet(shell, "getter", undefined), 12);
  assert.notEqual(state.memory[LEASE_EPOCH_IDX], epoch);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "data", undefined), 11);
  assert.deepEqual(state.calls.map((call) => call.name), ["shimGetId"]);
  assert.equal(state.calls[0].args[1], dataKey);
  assert.notEqual(dataKey, accessorKey);
});

test("V8 return scratch strings decode ascii and utf16 after memory replacement", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  env.__ks_bridge_proxy_traps();
  const memory = new WebAssembly.Memory({ initial: 1 });
  state.memory = new Uint32Array(memory.buffer);
  state.memory[V8_META_IDX] = 13;
  state.memory[V8_META_IDX + 1] = ((10 << 16) | 3) >>> 0;
  new Uint8Array(memory.buffer, state.stringOffset, 3).set([65, 0, 66]);
  assert.equal(env.__ksV8Ret(Number.NaN), "A\0B");

  const fresh = new Uint32Array(state.memory.length * 2);
  fresh.set(state.memory);
  state.memory = fresh;
  state.memory[V8_META_IDX] = 13;
  state.memory[V8_META_IDX + 1] = ((10 << 16) | 14) >>> 0;
  new Uint8Array(fresh.buffer, state.stringOffset, 14).set(
    Array.from("abcdefghijklmn", (c) => c.charCodeAt(0)),
  );
  assert.equal(env.__ksV8Ret(Number.NaN), "abcdefghijklmn");

  state.memory[V8_META_IDX] = 13;
  state.memory[V8_META_IDX + 1] = ((9 << 16) | 2) >>> 0;
  new Uint16Array(fresh.buffer, state.stringOffset, 2).set([0x76, 0x35]);
  assert.equal(env.__ksV8Ret(Number.NaN), "v5");
  state.memory[V8_META_IDX + 1] = ((11 << 16) | 2) >>> 0;
  new Uint16Array(fresh.buffer, state.stringOffset, 2).set([0x76, 0xd800]);
  assert.equal(env.__ksV8Ret(Number.NaN), "v\ud800");
});

test("short scratch decode reads ascii at non-zero offsets and refreshes views", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const base = state.stringOffset;
  new Uint8Array(state.memory.buffer, base + 8, 2).set([104, 105]);
  let seen = null;
  env.__ks_v8_mirror_set(1, {
    method(a) {
      seen = a;
      return 1;
    },
  });
  env.__ks_v8_key_set(1, "method");
  assert.equal(env.__ks_v8_call_method_s1(1, 1, 10, (8 << 16) | 2), 1);
  assert.equal(seen, "hi");
  const grown = new Uint32Array(state.memory.length * 2);
  grown.set(state.memory);
  state.memory = grown;
  new Uint8Array(grown.buffer, base + 4, 4).set([116, 101, 115, 116]);
  assert.equal(env.__ks_str_from_ascii_buf(0), "");
  const view = new Uint8Array(grown.buffer, base + 2048, 4);
  view.set([116, 101, 115, 116]);
  assert.equal(env.__ks_str_from_ascii_buf(4), "test");
});

test("construct fast path pins into the pre-allocated slot without eager lease packing", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Promise.prototype, 0]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
  }
  env.__ks_v8_mirror_set(3, V8Class);
  const preSlot = 7;
  const preWeak = 2 * U32 + 5;
  const inst = env.__ks_v8_construct_s2(3, 0x44, 5, 6, preSlot, preWeak);
  assert.ok(inst instanceof V8Class);
  assert.equal(inst.a, 5);
  assert.equal(inst.b, 6);
  assert.equal(state.memory[HOST_META_IDX + 9], 1);
  assert.equal(env.__ksV8Mirror[preSlot], inst);
  assert.equal(env.__ksV8BoaCache.get(inst), preWeak);
  assert.equal(readConstructPack(state).length, 0);
  class NoKnownKeys {
    constructor() {
      this.x = 1;
      this.y = 2;
    }
  }
  env.__ks_v8_mirror_set(4, NoKnownKeys);
  env.__ks_v8_construct_s0(4, 8, 2 * U32 + 6);
  assert.equal(readConstructPack(state).length, 0);
  assert.equal(state.memory[HOST_META_IDX + 9], 1);
  assert.equal(env.__ksV8Mirror[8].x, 1);
});

test("construct hot result packs own primitive props and verifies prototype method hint", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return this.a + this.b;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  const base = state.planOffset >>> 2;
  const inst = env.__ks_v8_construct_s2(1, 0x44, 5, 6, 7, 2 * U32 + 5);
  assert.ok(inst instanceof V8Class);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  const aBits = f64Words(5);
  const bBits = f64Words(6);
  assert.equal(state.memory[base + 4], 1);
  assert.equal(state.memory[base + 5], (7 << 8) | 4);
  assert.equal(state.memory[base + 6], aBits[0]);
  assert.equal(state.memory[base + 7], aBits[1]);
  assert.equal(state.memory[base + 8], 2);
  assert.equal(state.memory[base + 9], (7 << 8) | 4);
  assert.equal(state.memory[base + 10], bBits[0]);
  assert.equal(state.memory[base + 11], bBits[1]);

  assert.equal(env.__ks_v8_probe_fn_plan(7, 3, 0), -1);
  const second = env.__ks_v8_construct_s2(1, 0x44, 7, 8, 8, 2 * U32 + 6);
  assert.ok(second instanceof V8Class);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 3);
  assert.equal(state.memory[base + 2], 1);
  assert.equal(state.memory[base + 3], 0);
});

test("pure construct result writes ctor source only for immutable class prototypes", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(
    new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]),
  );
  env.__ks_v8_key_set(1, "a");
  class ImmutableCtor {
    constructor(a) {
      this.a = a;
    }
  }
  function WritableCtor(a) {
    this.a = a;
  }
  env.__ks_v8_mirror_set(1, ImmutableCtor);
  env.__ks_v8_mirror_set(2, WritableCtor);
  const base = state.planOffset >>> 2;
  const expectedSource = Function.prototype.toString.call(ImmutableCtor);
  const first = env.__ks_v8_construct_s1(1, 4, 3, 3, 2 * U32 + 5);
  assert.ok(first instanceof ImmutableCtor);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 20], expectedSource.length);
  let src = "";
  for (let i = 0; i < expectedSource.length; i++) {
    const word = state.memory[base + 21 + (i >>> 2)];
    src += String.fromCharCode((word >>> ((i & 3) * 8)) & 0xff);
  }
  assert.equal(src, expectedSource);

  const second = env.__ks_v8_construct_s1(2, 4, 5, 4, 2 * U32 + 6);
  assert.ok(second instanceof WritableCtor);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 20], 0);
});

test("lazy materialize creates class instance with own data props and pins mirror", () => {
  let state;
  const loaded = loadBridgePreamble({
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  class V8Class {
    constructor(a, b) {
      this.x = a;
      this.y = b;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  env.__ks_v8_key_set(1, "x");
  env.__ks_v8_key_set(2, "y");
  let setterCalls = 0;
  Object.defineProperty(V8Class.prototype, "x", {
    configurable: true,
    set() {
      setterCalls += 1;
    },
  });
  const base = state.planOffset >>> 2;
  const xBits = f64Words(42);
  const yBits = f64Words(-3.5);
  state.memory[base + 4] = 1;
  state.memory[base + 6] = xBits[0];
  state.memory[base + 7] = xBits[1];
  state.memory[base + 8] = 2;
  state.memory[base + 10] = yBits[0];
  state.memory[base + 11] = yBits[1];
  const preWeak = 2 * U32 + 5;
  const o = env.__ks_v8_materialize_lazy(1, 2, 9, preWeak);
  assert.ok(o instanceof V8Class);
  assert.equal(Object.getPrototypeOf(o), V8Class.prototype);
  assert.deepEqual(Object.keys(o), ["x", "y"]);
  assert.deepEqual(Object.getOwnPropertyDescriptor(o, "x"), {
    value: 42,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  assert.deepEqual(Object.getOwnPropertyDescriptor(o, "y"), {
    value: -3.5,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  assert.equal(setterCalls, 0);
  assert.equal(env.__ksV8Mirror[9], o);
  assert.equal(env.__ksV8MirrorSlots.get(o), 9);
  assert.equal(env.__ksV8BoaCache.get(o), preWeak);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[HOST_META_IDX + 9], 1);
});

test("lazy materialize bails on missing constructor or key without pinning", () => {
  let state;
  const loaded = loadBridgePreamble({
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  class V8Class {
    constructor(a) {
      this.x = a;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  env.__ks_v8_key_set(1, "x");
  const base = state.planOffset >>> 2;
  const bits = f64Words(7);
  state.memory[base + 4] = 1;
  state.memory[base + 6] = bits[0];
  state.memory[base + 7] = bits[1];
  assert.equal(env.__ks_v8_materialize_lazy(5, 0, 9, 2 * U32 + 5), undefined);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[HOST_META_IDX + 9], 2);
  assert.equal(env.__ksV8Mirror[9], undefined);
  state.memory[base + 4] = 7;
  assert.equal(env.__ks_v8_materialize_lazy(1, 1, 10, 2 * U32 + 6), undefined);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[HOST_META_IDX + 9], 2);
  assert.equal(env.__ksV8Mirror[10], undefined);
});

test("construct hot result skips prototype method hint when an own key shadows it", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "total");
  class Shade {
    constructor(a, shadow) {
      this.a = a;
      if (shadow) this.total = 7;
    }
    total() {
      return this.a;
    }
  }
  env.__ks_v8_mirror_set(1, Shade);
  const base = state.planOffset >>> 2;
  const first = env.__ks_v8_construct_s2(1, 0x44, 1, 0, 3, 2 * U32 + 5);
  assert.ok(first instanceof Shade);
  assert.equal(state.memory[HOST_META_IDX + 9], 4);
  assert.equal(state.memory[base], 1);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(env.__ks_v8_probe_fn_plan(3, 2, 0), -1);

  const second = env.__ks_v8_construct_s2(1, 0x44, 2, 1, 4, 2 * U32 + 6);
  assert.equal(second.total, 7);
  assert.equal(state.memory[HOST_META_IDX + 9], 4);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
});

test("construct hot result rejects mutated prototype methods without invoking getters", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "total");
  class Mut {
    constructor(a) {
      this.a = a;
    }
    total() {
      return this.a;
    }
  }
  env.__ks_v8_mirror_set(1, Mut);
  const base = state.planOffset >>> 2;
  const first = env.__ks_v8_construct_s1(1, 4, 1, 3, 2 * U32 + 5);
  assert.ok(first instanceof Mut);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(env.__ks_v8_probe_fn_plan(3, 2, 0), -1);

  Mut.prototype.total = function replacement() {
    return 99;
  };
  env.__ks_v8_construct_s1(1, 4, 2, 4, 2 * U32 + 6);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base], 1);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);

  let getterCalls = 0;
  Object.defineProperty(Mut.prototype, "total", {
    configurable: true,
    get() {
      getterCalls += 1;
      return function replacement() {
        return 1;
      };
    },
  });
  env.__ks_v8_construct_s1(1, 4, 3, 5, 2 * U32 + 7);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(getterCalls, 0);
});

test("construct hot result skips packing through proxy prototypes or proxy instances", () => {
  const originalDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    keepProxy: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  try {
    env.__ks_bridge_tramp_shims();
    env.__ks_bridge_set_intrinsic_protos(
      new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]),
    );
    env.__ks_v8_key_set(1, "a");
    let traps = 0;
    const protoProxy = new Proxy(
      {
        total() {
          return 1;
        },
      },
      {
        ownKeys(target) {
          traps += 1;
          return Reflect.ownKeys(target);
        },
        getOwnPropertyDescriptor(target, key) {
          traps += 1;
          return Reflect.getOwnPropertyDescriptor(target, key);
        },
        getPrototypeOf(target) {
          traps += 1;
          return Reflect.getPrototypeOf(target);
        },
      },
    );
    const Ctor = function () {
      this.a = 5;
    };
    Ctor.prototype = protoProxy;
    env.__ks_v8_mirror_set(1, Ctor);
    const base = state.planOffset >>> 2;
    const inst = env.__ks_v8_construct_s0(1, 3, 2 * U32 + 5);
    assert.equal(inst.a, 5);
    assert.equal(state.memory[HOST_META_IDX + 9], 0);
    assert.equal(state.memory[base], 0);
    assert.equal(state.memory[base + 3], 0);
    assert.equal(traps, 0);

    class Holder {
      constructor() {
        return new Proxy(
          { a: 5 },
          {
            ownKeys(target) {
              traps += 1;
              return Reflect.ownKeys(target);
            },
            getOwnPropertyDescriptor(target, key) {
              traps += 1;
              return Reflect.getOwnPropertyDescriptor(target, key);
            },
            getPrototypeOf(target) {
              traps += 1;
              return Reflect.getPrototypeOf(target);
            },
          },
        );
      }
    }
    env.__ks_v8_mirror_set(2, Holder);
    const proxyInst = env.__ks_v8_construct_s0(2, 4, 2 * U32 + 6);
    assert.equal(typeof proxyInst, "object");
    assert.equal(state.memory[HOST_META_IDX + 9], 0);
    assert.equal(traps, 0);
  } finally {
    if (originalDesc) Reflect.defineProperty(globalThis, "Proxy", originalDesc);
  }
});

test("construct fast path stays cold for promise, array, intrinsic, existing and throwing returns", () => {
  const { env, state } = loadBridgePreamble();
  env.__ks_bridge_set_intrinsic_protos(
    new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]),
  );
  const shared = { shared: true };
  env.__ksV8BoaCache.set(shared, 21);
  const thrown = new Error("ctor boom");
  class Cold {
    constructor(kind) {
      if (kind === 1) return Promise.resolve(1);
      if (kind === 2) return [];
      if (kind === 3) return Object.prototype;
      if (kind === 4) return shared;
      if (kind === 5) return function returnedFn() {};
      throw thrown;
    }
  }
  env.__ks_v8_mirror_set(1, Cold);
  for (const kind of [1, 2, 3, 4, 5]) {
    const preSlot = 20 + kind;
    const preWeak = 9 * U32 + kind;
    const out = env.__ks_v8_construct_s1(1, 4, kind, preSlot, preWeak);
    assert.equal(state.memory[HOST_META_IDX + 9], 0, `cold outcome ${kind}`);
    assert.equal(env.__ksV8Mirror[preSlot], undefined, `unused mirror slot ${kind}`);
    if (kind === 4) assert.equal(out, shared);
    else if (kind !== 3) assert.equal(typeof out, kind === 5 ? "function" : "object");
  }
  assert.equal(env.__ksV8BoaCache.get(shared), 21);
  assert.equal(env.__ksV8Mirror[24], undefined);
  const out = env.__ks_v8_construct_s1(1, 4, 6, 30, 9 * U32 + 6);
  assert.equal(out, thrown);
  assert.equal(state.memory[HOST_META_IDX + 9], 2);
  assert.equal(env.__ksV8Mirror[30], undefined);
});

test("pure ES6 constructor takes zero-epoch outcome 5 and packs props plus verified method hint", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 3 + this.b * 7) | 0;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  const base = state.planOffset >>> 2;
  const inst = env.__ks_v8_construct_s2(1, 68, 10, 20, 3, 2 * U32 + 5);
  assert.ok(inst instanceof V8Class);
  assert.equal(inst.total(), 170);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  const aBits = f64Words(10);
  const bBits = f64Words(20);
  assert.equal(state.memory[base + 4], 1);
  assert.equal(state.memory[base + 5], (7 << 8) | 4);
  assert.equal(state.memory[base + 6], aBits[0]);
  assert.equal(state.memory[base + 7], aBits[1]);
  assert.equal(state.memory[base + 8], 2);
  assert.equal(state.memory[base + 9], (7 << 8) | 4);
  assert.equal(state.memory[base + 10], bBits[0]);
  assert.equal(state.memory[base + 11], bBits[1]);
  assert.equal(env.__ks_v8_probe_fn_plan(3, 3, 0), -1);
  const second = env.__ks_v8_construct_s2(1, 68, 3, 4, 4, 2 * U32 + 6);
  assert.ok(second instanceof V8Class);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 1], 3);
  assert.equal(state.memory[base + 2], 1);
  assert.equal(state.memory[base + 3], 0);
});

test("pure function constructor takes zero-epoch outcome 5", () => {
  let state;
  const loaded = loadBridgePreamble({
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "x");
  env.__ks_v8_key_set(2, "y");
  function Point(x, y) {
    this.x = x + 1;
    this.y = y * 2;
  }
  env.__ks_v8_mirror_set(1, Point);
  const base = state.planOffset >>> 2;
  const inst = env.__ks_v8_construct_s2(1, 68, 1, 2, 3, 2 * U32 + 5);
  assert.ok(inst instanceof Point);
  assert.equal(inst.x, 2);
  assert.equal(inst.y, 4);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 3], 1);
  const xBits = f64Words(2);
  const yBits = f64Words(4);
  assert.equal(state.memory[base + 4], 1);
  assert.equal(state.memory[base + 5], (7 << 8) | 4);
  assert.equal(state.memory[base + 6], xBits[0]);
  assert.equal(state.memory[base + 7], xBits[1]);
  assert.equal(state.memory[base + 8], 2);
  assert.equal(state.memory[base + 9], (7 << 8) | 4);
  assert.equal(state.memory[base + 10], yBits[0]);
  assert.equal(state.memory[base + 11], yBits[1]);
});

test("pure constructor parser rejects fields, setters, free identifiers, derived classes and returns", () => {
  const originalDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  let state;
  const loaded = loadBridgePreamble({
    keepProxy: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  try {
    env.__ks_bridge_tramp_shims();
    env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
    env.__ks_v8_key_set(1, "a");
    env.__ks_v8_key_set(2, "b");
    env.__ks_v8_key_set(3, "total");
    let bumped = 0;
    function bump() {
      bumped += 1;
      return bumped;
    }
    class Evil {
      x = bump();
      constructor(a) {
        this.a = a;
      }
    }
    env.__ks_v8_mirror_set(1, Evil);
    const evil = env.__ks_v8_construct_s1(1, 4, 3, 10, 2 * U32 + 5);
    assert.equal(evil.a, 3);
    assert.equal(evil.x, 1);
    assert.equal(bumped, 1);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);

    let setterCalls = 0;
    let setValue = 0;
    class Setter {
      constructor(a) {
        this.a = a;
      }
    }
    Object.defineProperty(Setter.prototype, "a", {
      configurable: true,
      set(v) {
        setterCalls += 1;
        setValue = v;
      },
    });
    env.__ks_v8_mirror_set(2, Setter);
    const setInst = env.__ks_v8_construct_s1(2, 4, 7, 11, 2 * U32 + 6);
    assert.equal(setInst.a, undefined);
    assert.equal(setterCalls, 1);
    assert.equal(setValue, 7);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);

    let g = 1;
    class Free {
      constructor(a) {
        this.a = a + g;
      }
    }
    env.__ks_v8_mirror_set(3, Free);
    const free = env.__ks_v8_construct_s1(3, 4, 4, 12, 2 * U32 + 7);
    assert.equal(free.a, 5);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);

    class Base {}
    class Sub extends Base {
      constructor(a) {
        super();
        this.a = a;
      }
    }
    env.__ks_v8_mirror_set(4, Sub);
    const sub = env.__ks_v8_construct_s1(4, 4, 6, 13, 2 * U32 + 8);
    assert.equal(sub.a, 6);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);

    class Ret {
      constructor(a) {
        this.a = a;
        return {};
      }
    }
    env.__ks_v8_mirror_set(5, Ret);
    const ret = env.__ks_v8_construct_s1(5, 4, 8, 14, 2 * U32 + 9);
    assert.equal(typeof ret, "object");
    assert.equal(ret.a, undefined);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);
  } finally {
    if (originalDesc) Reflect.defineProperty(globalThis, "Proxy", originalDesc);
  }
});

test("pure constructor cache revalidates mutated prototypes and non-numeric args skip pure path", () => {
  const originalDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  let state;
  const loaded = loadBridgePreamble({
    keepProxy: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  try {
    env.__ks_bridge_tramp_shims();
    env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
    env.__ks_v8_key_set(1, "a");
    env.__ks_v8_key_set(2, "b");

    class Warm {
      constructor(a) {
        this.a = a;
      }
    }
    env.__ks_v8_mirror_set(1, Warm);
    const first = env.__ks_v8_construct_s1(1, 4, 5, 20, 2 * U32 + 10);
    assert.equal(first.a, 5);
    assert.equal(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 0);
    let postSetter = 0;
    Object.defineProperty(Warm.prototype, "a", {
      configurable: true,
      set(v) {
        postSetter = v;
      },
    });
    const after = env.__ks_v8_construct_s1(1, 4, 6, 21, 2 * U32 + 11);
    assert.equal(after.a, undefined);
    assert.equal(postSetter, 6);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);

    function WarmProxy(a) {
      this.a = a;
    }
    env.__ks_v8_mirror_set(2, WarmProxy);
    const warmProxy = env.__ks_v8_construct_s1(2, 4, 7, 22, 2 * U32 + 12);
    assert.equal(warmProxy.a, 7);
    assert.equal(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 0);
    let traps = 0;
    const protoProxy = new env.__ksProxyWrapper(
      {},
      {
        get(t, k, r) {
          traps += 1;
          return Reflect.get(t, k, r);
        },
        getOwnPropertyDescriptor(t, k) {
          traps += 1;
          return Reflect.getOwnPropertyDescriptor(t, k);
        },
        getPrototypeOf(t) {
          traps += 1;
          return Reflect.getPrototypeOf(t);
        },
        ownKeys(t) {
          traps += 1;
          return Reflect.ownKeys(t);
        },
      },
    );
    WarmProxy.prototype = protoProxy;
    const proxied = env.__ks_v8_construct_s1(2, 4, 8, 23, 2 * U32 + 13);
    assert.equal(proxied.a, 8);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);
    assert.equal(traps, 0);

    let coercions = 0;
    class Coerce {
      constructor(a, b) {
        this.a = a;
        this.b = b + 1;
      }
    }
    env.__ks_v8_mirror_set(3, Coerce);
    const arg = {
      valueOf() {
        coercions += 1;
        return 41;
      },
    };
    env.__ks_v8_mirror_set(9, arg);
    const coerced = env.__ks_v8_construct_s2(3, 4 | (13 << 4), 7, 9, 24, 2 * U32 + 14);
    assert.equal(coerced.a, 7);
    assert.equal(coerced.b, 42);
    assert.equal(coercions, 1);
    assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
    assert.equal(state.memory[HOST_META_IDX + 4], 1);
  } finally {
    if (originalDesc) Reflect.defineProperty(globalThis, "Proxy", originalDesc);
  }
});

test("pure constructor epoch cache hits pack props with zero descriptor probes", () => {
  const origGopd = Reflect.getOwnPropertyDescriptor;
  let gopdCalls = 0;
  Reflect.getOwnPropertyDescriptor = function (obj, key) {
    gopdCalls += 1;
    return origGopd(obj, key);
  };
  let loaded;
  let state;
  try {
    loaded = loadBridgePreamble({
      ascii: true,
      rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
    });
  } finally {
    Reflect.getOwnPropertyDescriptor = origGopd;
  }
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 3 + this.b * 7) | 0;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  const base = state.planOffset >>> 2;
  assert.ok(base + 174 < state.memory.length);
  state.memory[base + 174] = 7;
  gopdCalls = 0;
  const first = env.__ks_v8_construct_s2(1, 68, 10, 20, 3, 2 * U32 + 5);
  assert.ok(first instanceof V8Class);
  assert.equal(first.total(), 170);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.ok(gopdCalls > 0);
  const aBits = f64Words(10);
  const bBits = f64Words(20);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(state.memory[base + 4], 1);
  assert.equal(state.memory[base + 5], (7 << 8) | 4);
  assert.equal(state.memory[base + 6], aBits[0]);
  assert.equal(state.memory[base + 7], aBits[1]);
  assert.equal(state.memory[base + 8], 2);
  assert.equal(state.memory[base + 9], (7 << 8) | 4);
  assert.equal(state.memory[base + 10], bBits[0]);
  assert.equal(state.memory[base + 11], bBits[1]);

  gopdCalls = 0;
  const second = env.__ks_v8_construct_s2(1, 68, 3, 4, 4, 2 * U32 + 6);
  assert.ok(second instanceof V8Class);
  assert.equal(second.a, 3);
  assert.equal(second.b, 4);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(gopdCalls, 0);
  const a2Bits = f64Words(3);
  const b2Bits = f64Words(4);
  assert.equal(state.memory[base], 2);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(state.memory[base + 4], 1);
  assert.equal(state.memory[base + 5], (7 << 8) | 4);
  assert.equal(state.memory[base + 6], a2Bits[0]);
  assert.equal(state.memory[base + 7], a2Bits[1]);
  assert.equal(state.memory[base + 8], 2);
  assert.equal(state.memory[base + 9], (7 << 8) | 4);
  assert.equal(state.memory[base + 10], b2Bits[0]);
  assert.equal(state.memory[base + 11], b2Bits[1]);

  let setterCalls = 0;
  Object.defineProperty(V8Class.prototype, "a", {
    configurable: true,
    set(v) {
      setterCalls += 1;
      assert.equal(v, 5);
    },
  });
  state.memory[base + 174] = 8;
  const third = env.__ks_v8_construct_s2(1, 68, 5, 6, 5, 2 * U32 + 7);
  assert.ok(third instanceof V8Class);
  assert.equal(third.a, undefined);
  assert.equal(third.b, 6);
  assert.equal(setterCalls, 1);
  assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 1);
});

test("pure constructor epoch cache invalidates on mirror slot overwrite within same epoch", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  class First {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
  }
  env.__ks_v8_mirror_set(1, First);
  const base = state.planOffset >>> 2;
  state.memory[base + 174] = 7;
  const first = env.__ks_v8_construct_s2(1, 68, 1, 2, 3, 2 * U32 + 5);
  assert.equal(first.a, 1);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  const cached = env.__ks_v8_construct_s2(1, 68, 3, 4, 4, 2 * U32 + 6);
  assert.equal(cached.a, 3);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);

  let setterCalls = 0;
  class Other {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
  }
  Object.defineProperty(Other.prototype, "b", {
    configurable: true,
    set(v) {
      setterCalls += 1;
      assert.equal(v, 6);
    },
  });
  env.__ks_v8_mirror_set(1, Other);
  const other = env.__ks_v8_construct_s2(1, 68, 5, 6, 5, 2 * U32 + 7);
  assert.ok(other instanceof Other);
  assert.equal(other.a, 5);
  assert.equal(other.b, undefined);
  assert.equal(setterCalls, 1);
  assert.notEqual(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 1);
});

test("pure constructor epoch cache invalidates on prototype method hint", () => {
  const origGopd = Reflect.getOwnPropertyDescriptor;
  let gopdCalls = 0;
  Reflect.getOwnPropertyDescriptor = function (obj, key) {
    gopdCalls += 1;
    return origGopd(obj, key);
  };
  let loaded;
  let state;
  try {
    loaded = loadBridgePreamble({
      ascii: true,
      rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
    });
  } finally {
    Reflect.getOwnPropertyDescriptor = origGopd;
  }
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_tramp_shims();
  env.__ks_bridge_set_intrinsic_protos(new WeakMap([[Object.prototype, 0], [Promise.prototype, 1]]));
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  class V8Class {
    constructor(a, b) {
      this.a = a;
      this.b = b;
    }
    total() {
      return (this.a * 3 + this.b * 7) | 0;
    }
  }
  env.__ks_v8_mirror_set(1, V8Class);
  const base = state.planOffset >>> 2;
  state.memory[base + 174] = 7;
  const first = env.__ks_v8_construct_s2(1, 68, 10, 20, 3, 2 * U32 + 5);
  assert.equal(first.total(), 170);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[base + 1], 0);
  assert.equal(state.memory[base + 2], 0);
  assert.equal(state.memory[base + 3], 1);
  assert.equal(env.__ks_v8_probe_fn_plan(3, 3, 0), -1);

  gopdCalls = 0;
  const second = env.__ks_v8_construct_s2(1, 68, 3, 4, 4, 2 * U32 + 6);
  assert.ok(second instanceof V8Class);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 1], 3);
  assert.equal(state.memory[base + 2], 1);
  assert.equal(state.memory[base + 3], 0);
  assert.ok(gopdCalls > 0);

  gopdCalls = 0;
  const third = env.__ks_v8_construct_s2(1, 68, 5, 6, 5, 2 * U32 + 7);
  assert.ok(third instanceof V8Class);
  assert.equal(third.a, 5);
  assert.equal(third.b, 6);
  assert.equal(state.memory[HOST_META_IDX + 9], 5);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[base + 1], 3);
  assert.equal(state.memory[base + 2], 1);
  assert.equal(state.memory[base + 3], 0);
  assert.equal(gopdCalls, 0);
});

test("new Boa hydration serves inherited methods without a crossing and expires on mutation", () => {
  const { env, state } = loadBridgePreamble();
  const handler = { get: env.__ksBridgeTrapGet, set: env.__ksBridgeTrapSet, has: env.__ksBridgeTrapHas };
  env.__ks_bridge_set_handler(handler);
  assert.equal(env.__ks_bridge_set_fr(new FinalizationRegistry(() => {})), true);
  const methodFn = function total() {
    return 42;
  };
  env.__ks_v8_boa_slot_set(9, methodFn);
  const handle = 2 * U32 + 31;
  const proxySlot = 3 * U32 + 5;
  const buf = 1024;
  state.memory[6] = 11;
  state.memory[7] = buf * 4;
  state.memory[buf] = handle >>> 0;
  state.memory[buf + 1] = 2;
  state.memory[buf + 2] = proxySlot >>> 0;
  state.memory[buf + 3] = 3;
  state.memory[buf + 4] = 0;
  state.memory[buf + 5] = 2;
  const bits = f64Words(5);
  writeNewObjEntry(state, buf, 0, "a", 4, bits[0], bits[1]);
  writeNewObjEntry(state, buf, 1, "total", 6, 9, 0);
  state.calls.length = 0;
  const proxy = env.__ksV8Ret(NaN);
  assert.equal(proxy.a, 5);
  assert.equal(proxy.total, methodFn);
  assert.equal(proxy.total(), 42);
  assert.deepEqual(state.calls, []);

  const protoShell = targetForHandle(env, 99);
  state.fns.shimSet = () => true;
  assert.equal(env.__ksBridgeTrapSet(protoShell, "total", () => 7, undefined), true);
  let crossings = 0;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 77;
  };
  state.calls.length = 0;
  assert.equal(proxy.total, 77);
  assert.equal(crossings, 1);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimGetId"]);
  assert.equal(proxy.total, 77);
  assert.equal(crossings, 1);

  state.fns.shimSet = () => true;
  state.calls.length = 0;
  proxy.a = 9;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 9;
  };
  crossings = 0;
  state.calls.length = 0;
  assert.equal(proxy.a, 9);
  assert.equal(crossings, 1);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimGetId"]);
});

test("own-data writes preserve other leases while prototype mutation invalidates hydrated methods", () => {
  const { env, state } = loadBridgePreamble();
  const handler = { get: env.__ksBridgeTrapGet, set: env.__ksBridgeTrapSet, has: env.__ksBridgeTrapHas };
  env.__ks_bridge_set_handler(handler);
  assert.equal(env.__ks_bridge_set_fr(new FinalizationRegistry(() => {})), true);
  const methodFn = function total() {
    return 42;
  };
  env.__ks_v8_boa_slot_set(9, methodFn);
  const handle = 2 * U32 + 31;
  const proxySlot = 3 * U32 + 5;
  const buf = 1024;
  state.memory[6] = 11;
  state.memory[7] = buf * 4;
  state.memory[buf] = handle >>> 0;
  state.memory[buf + 1] = 2;
  state.memory[buf + 2] = proxySlot >>> 0;
  state.memory[buf + 3] = 3;
  state.memory[buf + 4] = 0;
  state.memory[buf + 5] = 2;
  const bits = f64Words(5);
  writeNewObjEntry(state, buf, 0, "a", 4, bits[0], bits[1]);
  writeNewObjEntry(state, buf, 1, "total", 6, 9, 0);
  const proxy = env.__ksV8Ret(NaN);
  assert.equal(proxy.a, 5);
  assert.equal(proxy.total, methodFn);
  const hydrated = env.__ksBoaLease.get(handle);
  assert.equal(hydrated.newVals.total, methodFn);

  const aHandle = 2 * U32 + 41;
  const bHandle = 2 * U32 + 42;
  const aShell = targetForHandle(env, aHandle);
  const bShell = targetForHandle(env, bHandle);
  const xKey = internKeyId(env, "x");
  state.fns.shimGetId = (h, keyId) => {
    assert.equal(keyId, xKey);
    setLeaseFlags(state, 1 | 2);
    return h === aHandle ? 1 : 2;
  };
  assert.equal(env.__ksBridgeTrapGet(aShell, "x", undefined), 1);
  assert.equal(env.__ksBridgeTrapGet(bShell, "x", undefined), 2);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(aShell, "x", 11, undefined), true);
  assert.equal(env.__ksBridgeTrapSet(bShell, "x", 22, undefined), true);
  assert.deepEqual(state.calls, []);
  assert.equal(env.__ksBoaLease.get(aHandle).vals[xKey], 11);
  assert.equal(env.__ksBoaLease.get(bHandle).vals[xKey], 22);
  assert.equal(hydrated.newVals.total, methodFn);

  env.__ksFlushDirtyLeases();
  state.calls.length = 0;
  const protoShell = targetForHandle(env, 99);
  state.fns.shimSet = () => true;
  assert.equal(env.__ksBridgeTrapSet(protoShell, "total", () => 7, undefined), true);
  assert.equal(hydrated.newVals, null);
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 77;
  };
  state.calls.length = 0;
  assert.equal(proxy.total, 77);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 1);
});

test("new Boa hydration builds inherited method wrappers with shared pins", () => {
  const registered = [];
  const original = FinalizationRegistry.prototype.register;
  let loaded;
  try {
    FinalizationRegistry.prototype.register = function (target, held) {
      registered.push({ target, held });
      return Reflect.apply(original, this, [target, held]);
    };
    loaded = loadBridgePreamble();
  } finally {
    FinalizationRegistry.prototype.register = original;
  }
  const { env, state } = loaded;
  env.__ks_bridge_set_handler({
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
    has: env.__ksBridgeTrapHas,
  });
  assert.equal(env.__ks_bridge_set_fr(new FinalizationRegistry(() => {})), true);
  const handle = 2 * U32 + 41;
  const proxySlot = 3 * U32 + 9;
  const fnHandle = 5 * U32 + 7;
  const buf = 1024;
  state.memory[6] = 11;
  state.memory[7] = buf * 4;
  state.memory[buf] = handle >>> 0;
  state.memory[buf + 1] = 2;
  state.memory[buf + 2] = proxySlot >>> 0;
  state.memory[buf + 3] = 3;
  state.memory[buf + 4] = 0;
  state.memory[buf + 5] = 1;
  writeNewObjEntry(state, buf, 0, "total", 7, fnHandle >>> 0, Math.floor(fnHandle / U32));
  const proxy = env.__ksV8Ret(NaN);
  const wrapper = proxy.total;
  assert.equal(typeof wrapper, "function");
  assert.equal(wrapper.name, "total");
  assert.equal(wrapper.length, 0);
  assert.equal(env.__ksOurV8.get(wrapper), fnHandle);
  assert.equal(wrapper.__ks_boa_handle_unwrap_7f2a__, fnHandle);
  const methodReg = registered.find((r) => r.target === wrapper);
  assert.ok(methodReg);
  assert.equal(methodReg.held, 4503599627370496 + fnHandle);
  assert.equal(Array.isArray(methodReg.held), false);
  const seen = [];
  state.fns.methodS0 = (...args) => {
    seen.push(args);
    return 64;
  };
  assert.equal(wrapper(), 64);
  assert.deepEqual(seen[0], [fnHandle, handle, 0, 0]);
  assert.equal(proxy.total(), 64);
  assert.deepEqual(seen[1], [fnHandle, handle, 10, handle]);
});

test("pingpong method call prehydrates scalar and string args across mutations", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 2 * U32 + 11;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(3, "id");
  env.__ks_v8_key_set(4, "kind");
  env.__ks_v8_key_set(1, "emit");
  const idKey = internKeyId(env, "id");
  const kindKey = internKeyId(env, "kind");
  env.__ks_v8_str_set(9, "tick");
  env.__ks_v8_str_set(10, "tock");
  env.__ks_v8_boa_slot_set(77, {});
  let methodCalls = 0;
  env.__ks_v8_mirror_set(0, {
    emit(evt, scale) {
      methodCalls += 1;
      const id = env.__ksBridgeTrapGet(shell, "id", undefined);
      const kind = env.__ksBridgeTrapGet(shell, "kind", undefined);
      return (id * 100 + kind.length * 10 + scale) | 0;
    },
  });
  state.fns.shimGetId = () => {
    throw new Error("prehydrated args must not cross for reads");
  };
  writePrehydrateHeader(state, 2, handle);
  const bits = f64Words(42);
  writePrehydrateEntry(state, 0, { boaKeyId: 3, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  writePrehydrateEntry(state, 1, { boaKeyId: 4, tag: 5, writable: false, w2: 9 });
  assert.equal(env.__ks_v8_call_method_s2(0, 1, 12 | (4 << 4), 77, 3), 4243);
  assert.equal(state.memory[PREHYDRATE_IDX], 0);
  assert.equal(methodCalls, 1);

  writePrehydrateHeader(state, 2, handle);
  const next = f64Words(7);
  writePrehydrateEntry(state, 0, { boaKeyId: 3, tag: 4, writable: true, w2: next[0], w3: next[1] });
  writePrehydrateEntry(state, 1, { boaKeyId: 4, tag: 5, writable: false, w2: 10 });
  assert.equal(env.__ks_v8_call_method_s2(0, 1, 12 | (4 << 4), 77, 3), 743);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.vals[idKey], 7);
  assert.equal(lease.vals[kindKey], "tock");
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 0);
});

test("non-prehydrated getter reads still cross, and V8 mutations flush before callbacks", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 2 * U32 + 13;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(3, "value");
  env.__ks_v8_key_set(4, "id");
  const valueKey = internKeyId(env, "value");
  const idKey = internKeyId(env, "id");
  let getterRuns = 0;
  state.fns.shimGetId = (_h, keyId) => {
    if (keyId === valueKey) {
      getterRuns += 1;
      setLeaseFlags(state, 1);
      return 5;
    }
    return 0;
  };
  writePrehydrateHeader(state, 1, handle);
  const bits = f64Words(1);
  writePrehydrateEntry(state, 0, { boaKeyId: 4, tag: 4, writable: true, w2: bits[0], w3: bits[1] });
  env.__ksMaybeApplyPrehydrate();
  assert.equal(env.__ksBridgeTrapGet(shell, "value", undefined), 5);
  assert.equal(getterRuns, 1);
  assert.equal(env.__ksBridgeTrapGet(shell, "value", undefined), 5);
  assert.equal(getterRuns, 1);

  let flushed = null;
  state.fns.shimSetId = (h, keyId, tag, num) => {
    flushed = [h, keyId, tag, num];
    return 1;
  };
  assert.equal(env.__ksBridgeTrapSet(shell, "id", 9, undefined), true);
  assert.equal(env.__ksBoaLease.get(handle).dirty[idKey], 9);
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  state.fns.callS2 = () => 11;
  state.calls.length = 0;
  assert.equal(callDispatch.c2(handle, undefined, 2, 3), 11);
  assert.deepEqual(state.calls.map((c) => c.name), ["shimSetId", "callS2"]);
  assert.deepEqual(flushed, [handle, idKey, 4, 9]);
  assert.equal(env.__ksBoaLease.get(handle).dirty, null);
});

test("scoped delete distinguishes leaf instances from prototype objects", () => {
  const { env, state } = loadBridgePreamble();
  const baseProto = { baseProp: 7 };
  const leaf = Object.create(baseProto);
  leaf.tmp = 1;
  env.__ks_v8_mirror_set(5, baseProto);
  env.__ks_v8_mirror_set(0, leaf);
  env.__ks_v8_key_set(1, "baseProp");
  env.__ks_v8_key_set(2, "tmp");
  const baseKey = internKeyId(env, "baseProp");
  const tmpKey = internKeyId(env, "tmp");
  assert.equal(env.__ks_v8_get_id_lease(0, baseKey, 1), 7);
  assert.equal(readLeaseFlags(state), 1 | 256);
  assert.equal(state.memory[LEASE_FLAGS_IDX + 4], 6);
  assert.equal(env.__ksV8MirrorSlots.get(baseProto), 5);
  assert.equal(env.__ksV8ProtoObjs.has(baseProto), true);

  const epoch = state.memory[LEASE_EPOCH_IDX];
  assert.equal(env.__ks_v8_del_id(0, tmpKey), 1);
  assert.equal(state.memory[LEASE_FLAGS_IDX], 0);
  assert.equal(state.memory[LEASE_FLAGS_IDX + 4] & 4, 0);
  assert.equal(state.memory[LEASE_FLAGS_IDX + 4] & 2, 2);
  assert.equal(state.memory[LEASE_EPOCH_IDX], epoch);

  assert.equal(env.__ks_v8_del_id(5, baseKey), 1);
  assert.equal(state.memory[LEASE_FLAGS_IDX + 4] & 4, 4);
  assert.equal(env.__ksV8ProtoObjs.has(baseProto), true);
});

test("positive has leases serve present keys without crossing until epoch changes", () => {
  const { env, state } = loadBridgePreamble();
  const shell = targetForHandle(env, 65);
  state.fns.shimHas = () => {
    setLeaseFlags(state, 32);
    return true;
  };
  assert.equal(env.__ksBridgeTrapHas(shell, "present"), true);
  assert.equal(env.__ksBridgeTrapHas(shell, "present"), true);
  assert.equal(state.calls.filter((c) => c.name === "shimHas").length, 1);
  state.memory[LEASE_EPOCH_IDX]++;
  assert.equal(env.__ksBridgeTrapHas(shell, "present"), true);
  assert.equal(state.calls.filter((c) => c.name === "shimHas").length, 2);
  state.fns.shimHas = () => {
    setLeaseFlags(state, 0);
    return true;
  };
  assert.equal(env.__ksBridgeTrapHas(shell, "unsafePresent"), true);
  assert.equal(env.__ksBridgeTrapHas(shell, "unsafePresent"), true);
  assert.equal(state.calls.filter((c) => c.name === "shimHas").length, 4);
});

test("top-of-trap has lease serves absent flags and falls through on new values, dirt and stale epoch", () => {
  const { env, state } = loadBridgePreamble();
  const shell = targetForHandle(env, 66);
  const lease = env.__ksLeaseEnsure(66);
  assert.ok(lease);
  env.__ksAttachShellLease(shell, 66, undefined);
  let hasCalls = 0;
  state.fns.shimHas = (handle) => {
    hasCalls += 1;
    setLeaseFlags(state, handle === 67 ? 32 : 64);
    return handle === 67;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapHas(shell, "absent"), false);
  assert.equal(env.__ksBridgeTrapHas(shell, "absent"), false);
  assert.equal(hasCalls, 1);
  assert.equal(lease.flags[internKeyId(env, "absent")], 64);
  assert.equal(lease.newVals, null);

  lease.newVals = { fresh: 1 };
  assert.equal(env.__ksBridgeTrapHas(shell, "fresh"), true);
  assert.equal(hasCalls, 1);
  lease.newVals = null;

  state.memory[LEASE_EPOCH_IDX] = (state.memory[LEASE_EPOCH_IDX] + 1) >>> 0;
  assert.equal(env.__ksBridgeTrapHas(shell, "absent"), false);
  assert.equal(hasCalls, 2);
  assert.equal(env.__ksBridgeTrapHas(shell, "absent"), false);
  assert.equal(hasCalls, 2);

  const dirtyShell = targetForHandle(env, 67);
  const dirtyLease = env.__ksLeaseEnsure(67);
  assert.ok(dirtyLease);
  env.__ksAttachShellLease(dirtyShell, 67, undefined);
  internKeyId(env, "w");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 5;
  };
  assert.equal(env.__ksBridgeTrapGet(dirtyShell, "w", undefined), 5);
  let setCalls = 0;
  state.fns.shimSetId = () => {
    setCalls += 1;
    return 1;
  };
  assert.equal(env.__ksBridgeTrapSet(dirtyShell, "w", 7, undefined), true);
  assert.equal(env.__ksBridgeTrapHas(dirtyShell, "w"), true);
  assert.equal(hasCalls, 3);
  assert.equal(setCalls, 1);
  assert.equal(env.__ksBridgeTrapHas(dirtyShell, "w"), true);
  assert.equal(hasCalls, 3);
});

test("function prototype reads lease through the V8-to-Boa cache", () => {
  const { env, state } = loadBridgePreamble();
  const classFn = class Base {};
  const handle = 70;
  env.__ks_v8_key_set(4, "prototype");
  const protoKey = internKeyId(env, "prototype");
  env.__ks_v8_mirror_set(0, classFn);
  assert.ok(Number.isNaN(env.__ks_v8_get_id_lease(0, 4, 1)));
  assert.equal(env.__ks_host_take_val(), classFn.prototype);
  assert.equal(readLeaseFlags(state), 1);
  assert.equal(env.__ksV8ProtoObjs.has(classFn), false);
  const protoSlot = env.__ksV8MirrorSlots.get(classFn.prototype);
  assert.equal(protoSlot, undefined);

  env.__ksOurV8.set(classFn, handle);
  let reads = 0;
  let fastIdCalls = 0;
  env.__ks_v8_boa_slot_set(7, classFn.prototype);
  state.fns.shimGetId = () => {
    fastIdCalls += 1;
    return 0;
  };
  state.fns.shimGet = () => {
    reads += 1;
    setLeaseFlags(state, 1 | 16);
    writeMeta(state, V8_META_IDX, 6, 7);
    return Number.NaN;
  };
  const first = env.__ksBridgeTrapGet(classFn, "prototype", undefined);
  assert.equal(first, classFn.prototype);
  const second = env.__ksBridgeTrapGet(classFn, "prototype", undefined);
  assert.equal(second, classFn.prototype);
  assert.equal(reads, 1);
  assert.equal(fastIdCalls, 0);
  assert.ok(env.__ksBoaLease.get(handle).flags[protoKey] !== undefined);
});

test("enum snapshot interns first-pass keys and preserves unsafe-shape rejection", () => {
  const seen = [];
  let nextId = 20;
  let env;
  let state;
  const rawWasm = {
    ks_bridge_enum_key_intern(flag) {
      let key;
      if (flag === 0x10000) {
        key = "";
      } else {
        const len = flag & 0x7fff;
        if (flag & 0x8000) {
          const units = new Uint16Array(state.memory.buffer, state.stringOffset + 2048, len);
          key = String.fromCharCode(...units);
        } else {
          const bytes = new Uint8Array(state.memory.buffer, state.stringOffset + 2048, len);
          key = new TextDecoder().decode(bytes);
        }
      }
      seen.push(key);
      const id = nextId++;
      env.__ks_v8_key_set(id, key);
      return id;
    },
  };
  const loaded = loadBridgePreamble({ ascii: true, rawWasm });
  env = loaded.env;
  state = loaded.state;
  const obj = { world: 1, "café": 2, "": 3 };
  Object.defineProperty(obj, "hidden", { value: 4, enumerable: false });
  obj[Symbol("s")] = 5;
  env.__ks_v8_mirror_set(0, obj);
  assert.equal(env.__ks_v8_enum_snapshot(0), 2);
  assert.deepEqual(readKeyBuf(state), [20, 21, 22]);
  assert.deepEqual(seen, ["world", "café", ""]);
  assert.equal(env.__ksBoaKeyIds.get("world"), 20);
  seen.length = 0;
  env.__ks_v8_mirror_set(1, { world: 9 });
  assert.equal(env.__ks_v8_enum_snapshot(1), 2);
  assert.deepEqual(readKeyBuf(state), [20]);
  assert.deepEqual(seen, []);
});

test("enum snapshot defers interning until all keys validate and rejects traps", () => {
  let interned = 0;
  const env = loadBridgePreamble({
    ascii: true,
    rawWasm: {
      ks_bridge_enum_key_intern() {
        interned += 1;
        return 0;
      },
    },
  }).env;
  const accessor = {};
  Object.defineProperty(accessor, "first", { value: 1, enumerable: true, configurable: true });
  Object.defineProperty(accessor, "getter", { enumerable: true, get: () => 2 });
  env.__ks_v8_mirror_set(0, accessor);
  assert.equal(env.__ks_v8_enum_snapshot(0), 0);
  assert.equal(interned, 0);

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(
    { a: 1 },
    {
      ownKeys(target) {
        trapCalls += 1;
        return Reflect.ownKeys(target);
      },
    },
  );
  env.__ks_v8_mirror_set(1, proxy);
  assert.equal(env.__ks_v8_enum_snapshot(1), 0);
  assert.equal(trapCalls, 0);
  assert.equal(interned, 0);

  env.__ks_v8_mirror_set(2, { ["x".repeat(65)]: 1 });
  assert.equal(env.__ks_v8_enum_snapshot(2), 0);
  assert.equal(interned, 0);
});

function writeSmallPlan(state, plan) {
  const base = state.planOffset >>> 2;
  const mem = state.memory;
  for (let i = 0; i < 172; i++) mem[base + i] = 0;
  const consts = plan.consts ?? [];
  const props = plan.props ?? [];
  const steps = plan.steps ?? [];
  const envProps = plan.envProps ?? [];
  const strConsts = plan.strConsts ?? [];
  const envHandle = plan.envHandle ?? 0;
  const flags = plan.flags ?? 0;
  mem[base] = flags >>> 0;
  mem[base + 170] = (plan.planEpoch ?? 1) >>> 0;
  mem[base + 171] = (plan.mathImulOk ?? 1) >>> 0;
  mem[base + 1] = (((plan.regCount ?? 0) |
    (steps.length << 8) |
    (props.length << 16) |
    (strConsts.length << 24)) >>> 0);
  mem[base + 2] = consts.length;
  mem[base + 3] = envHandle >>> 0;
  mem[base + 4] = envHandle >= U32 ? Math.floor(envHandle / U32) : 0;
  mem[base + 5] = envProps.length;
  for (let i = 0; i < consts.length; i++) mem[base + 6 + i] = consts[i] | 0;
  for (let i = 0; i < props.length; i++) mem[base + 22 + i] = props[i] >>> 0;
  for (let i = 0; i < steps.length; i++) {
    const step = steps[i];
    mem[base + 26 + i] =
      (step[0] | (step[1] << 8) | (step[2] << 16) | (step[3] << 24)) >>> 0;
  }
  for (let i = 0; i < envProps.length; i++) {
    const entry = envProps[i];
    const eb = base + 58 + i * 4;
    mem[eb] = entry.boaKeyId >>> 0;
    mem[eb + 1] = ((entry.tag | (entry.writable ? 16 : 0)) >>> 0);
    mem[eb + 2] = (entry.w2 ?? 0) >>> 0;
    mem[eb + 3] = (entry.w3 ?? 0) >>> 0;
  }
  if (strConsts.length > 0) {
    const u8 = new Uint8Array(mem.buffer);
    for (let s = 0; s < strConsts.length; s++) {
      const text = strConsts[s];
      const sb = base + 90 + s * 20;
      mem[sb] = text.length;
      const off = (sb + 1) * 4;
      for (let j = 0; j < text.length; j++) u8[off + j] = text.charCodeAt(j) & 0xff;
    }
  }
}

function writeCtorPlan(state, plan) {
  const base = state.planOffset >>> 2;
  const mem = state.memory;
  const prevPlanEpoch = mem[base + 170] >>> 0;
  for (let i = 0; i < 172; i++) mem[base + i] = 0;
  const consts = plan.consts ?? [];
  const props = plan.props ?? [];
  const steps = plan.steps ?? [];
  const methods = plan.methods ?? [];
  mem[base] = ((plan.flags ?? 64) | 64) >>> 0;
  mem[base + 170] = (plan.planEpoch ?? (prevPlanEpoch || 1)) >>> 0;
  mem[base + 171] = (plan.mathImulOk ?? 1) >>> 0;
  mem[base + 1] = (((plan.regCount ?? 0) |
    (steps.length << 8) |
    (props.length << 16) |
    ((plan.strConsts ?? []).length << 24)) >>> 0);
  mem[base + 2] = consts.length;
  const protoSlot = plan.protoSlot ?? 0;
  mem[base + 3] = protoSlot >>> 0;
  mem[base + 4] = protoSlot >= U32 ? Math.floor(protoSlot / U32) : 0;
  mem[base + 5] = methods.length;
  for (let i = 0; i < consts.length; i++) mem[base + 6 + i] = consts[i] | 0;
  for (let i = 0; i < props.length; i++) mem[base + 22 + i] = props[i] >>> 0;
  for (let i = 0; i < steps.length; i++) {
    const step = steps[i];
    mem[base + 26 + i] =
      (step[0] | (step[1] << 8) | (step[2] << 16) | (step[3] << 24)) >>> 0;
  }
  for (let i = 0; i < methods.length; i++) {
    const entry = methods[i];
    const mb = base + 58 + i * 4;
    mem[mb] = entry.boaKeyId >>> 0;
    mem[mb + 1] = 7;
    const fnHandle = entry.fnHandle;
    mem[mb + 2] = fnHandle >>> 0;
    mem[mb + 3] = fnHandle >= U32 ? Math.floor(fnHandle / U32) : 0;
  }
}

function loadPlanEnv(extraRawWasm = {}) {
  let state;
  const loaded = loadBridgePreamble({
    rawWasm: {
      ks_bridge_plan_buf_ptr: () => state.planOffset,
      ...extraRawWasm,
    },
  });
  state = loaded.state;
  loaded.env.__ks_bridge_tramp_shims();
  return { env: loaded.env, state };
}

test("small plan executes pure numeric and string length plans and bails on mismatches", () => {
  const { env, state } = loadPlanEnv();
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    regCount: 7,
    consts: [3, 1, 0],
    steps: [
      [0, 0, 0, 0],
      [2, 1, 0, 0],
      [13, 2, 0, 1],
      [2, 3, 1, 0],
      [11, 4, 2, 3],
      [2, 5, 2, 0],
      [15, 6, 4, 5],
      [37, 0, 6, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  assert.equal(plan.flags, 0);
  assert.equal(plan.regCount, 7);
  assert.equal(plan.stepCount, 8);
  assert.equal(plan.envEpoch, epoch);
  const run = (p, args, thisHandle = 0, ep = epoch) =>
    env.__ksRunSmallPlan(
      p,
      thisHandle,
      args[0],
      args[1],
      args[2],
      args[3],
      args[4],
      args.length,
      ep,
    );
  assert.equal(run(plan, [5]), 16);
  assert.equal(run(plan, [1.5]), 5);
  assert.equal(run(plan, [-4]), -11);
  assert.equal(run(plan, ["5"]), env.__ksPlanBail);
  assert.equal(run(plan, []), env.__ksPlanBail);
  assert.equal(run(plan, [7], 0, epoch + 1), 22);

  writeSmallPlan(state, {
    regCount: 2,
    steps: [
      [0, 0, 0, 0],
      [10, 1, 0, 0],
      [37, 0, 1, 0],
    ],
  });
  const lenPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(lenPlan);
  assert.equal(run(lenPlan, ["abc"]), 3);
  assert.equal(run(lenPlan, [""]), 0);
  assert.equal(run(lenPlan, [42]), env.__ksPlanBail);
  assert.equal(run(lenPlan, []), env.__ksPlanBail);

  writeSmallPlan(state, {
    regCount: 3,
    strConsts: ["n="],
    steps: [
      [4, 0, 0, 0],
      [0, 1, 0, 0],
      [11, 2, 0, 1],
      [37, 0, 2, 0],
    ],
  });
  const strPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(strPlan);
  assert.equal(strPlan.strConsts[0], "n=");
  assert.equal(run(strPlan, [5]), "n=5");
  assert.equal(run(strPlan, ["x"]), env.__ksPlanBail);
  assert.equal(run(strPlan, []), env.__ksPlanBail);
});

test("small plan this reads and staged writes validate lease epoch and writability", () => {
  const { env, state } = loadPlanEnv();
  const handle = 2 * U32 + 7;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(1, "x");
  const xKey = internKeyId(env, "x");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2);
    return 7;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "x", undefined), 7);
  const lease = env.__ksBoaLease.get(handle);
  assert.ok(lease);
  assert.equal(lease.flags[xKey], 5);
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 1,
    regCount: 4,
    props: [1],
    consts: [1],
    steps: [
      [1, 0, 0, 0],
      [36, 1, 0, 0],
      [2, 2, 0, 0],
      [11, 3, 1, 2],
      [37, 0, 3, 0],
    ],
  });
  const readPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(readPlan);
  assert.equal(readPlan.propNames[0], "x");
  assert.equal(readPlan.propKeyIds[0], xKey);
  const run = (p, args, thisHandle, ep = epoch) =>
    env.__ksRunSmallPlan(
      p,
      thisHandle,
      args[0],
      args[1],
      args[2],
      args[3],
      args[4],
      args.length,
      ep,
    );
  assert.equal(run(readPlan, [], handle), 8);
  assert.equal(run(readPlan, [], 0), env.__ksPlanBail);
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  assert.equal(run(readPlan, [], handle, epoch + 1), env.__ksPlanBail);
  state.memory[LEASE_EPOCH_IDX] = epoch;

  writeSmallPlan(state, {
    flags: 1 | 2,
    regCount: 2,
    props: [1],
    steps: [
      [0, 0, 0, 0],
      [1, 1, 0, 0],
      [9, 1, 0, 0],
      [37, 0, 255, 0],
    ],
  });
  const writePlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(writePlan);
  assert.equal(run(writePlan, [9], handle), undefined);
  assert.equal(lease.vals[xKey], 9);
  assert.equal(lease.dirty[xKey], 9);
  assert.equal(lease.queued, true);
  assert.equal(state.memory[LEASE_STATE_IDX], 3);
  state.fns.shimSetId = () => 1;
  env.__ksFlushDirtyLeases();
  assert.equal(lease.dirty, null);
  assert.equal(lease.queued, false);
  lease.flags[xKey] = 1;
  assert.equal(run(writePlan, [5], handle), env.__ksPlanBail);
  assert.equal(lease.vals[xKey], 9);
  assert.equal(lease.dirty, null);
  lease.flags[xKey] = 5;
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  assert.equal(run(writePlan, [5], handle, epoch + 1), env.__ksPlanBail);
  assert.equal(lease.dirty, null);
  assert.equal(lease.vals[xKey], 9);
});

test("small plan env hydration and accessor plans stay atomic and epoch bound", () => {
  const { env, state } = loadPlanEnv();
  const envHandle = 3 * U32 + 5;
  env.__ks_v8_key_set(7, "count");
  const countKey = internKeyId(env, "count");
  const epoch = state.memory[LEASE_EPOCH_IDX];
  const bits = f64Words(10);
  writeSmallPlan(state, {
    flags: 4 | 16,
    regCount: 2,
    props: [7],
    envHandle,
    envProps: [{ boaKeyId: 7, tag: 4, writable: true, w2: bits[0], w3: bits[1] }],
    steps: [
      [5, 0, 0, 0],
      [8, 1, 0, 0],
      [37, 0, 1, 0],
    ],
  });
  const getPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(getPlan);
  assert.equal(getPlan.envHandle, envHandle);
  const lease = env.__ksBoaLease.get(envHandle);
  assert.ok(lease);
  assert.equal(lease.epoch, epoch);
  assert.equal(lease.flags[countKey], 5);
  assert.equal(lease.vals[countKey], 10);
  const run = (p, args, ep = epoch) =>
    env.__ksRunSmallPlan(
      p,
      0,
      args[0],
      args[1],
      args[2],
      args[3],
      args[4],
      args.length,
      ep,
    );
  assert.equal(run(getPlan, []), 10);
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  assert.equal(run(getPlan, [], epoch + 1), env.__ksPlanBail);
  state.memory[LEASE_EPOCH_IDX] = epoch;

  writeSmallPlan(state, {
    flags: 4 | 16 | 2,
    regCount: 3,
    props: [7],
    envHandle,
    envProps: [{ boaKeyId: 7, tag: 4, writable: true, w2: bits[0], w3: bits[1] }],
    steps: [
      [0, 0, 0, 0],
      [5, 1, 0, 0],
      [9, 1, 0, 0],
      [0, 2, 1, 0],
      [10, 2, 2, 0],
      [37, 0, 255, 0],
    ],
  });
  const setPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(setPlan);
  assert.equal(run(setPlan, [20, 7]), env.__ksPlanBail);
  assert.equal(lease.vals[countKey], 10);
  assert.equal(lease.dirty, null);
  assert.equal(lease.queued, false);
  assert.equal(run(setPlan, [20, "ok"]), undefined);
  assert.equal(lease.vals[countKey], 20);
  assert.equal(lease.dirty[countKey], 20);
  assert.equal(lease.queued, true);
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  assert.equal(run(setPlan, [30, "ok"], epoch + 1), env.__ksPlanBail);
  assert.equal(lease.vals[countKey], 20);
});

test("small plan strict equality, jump and imul match pingpong cb semantics", () => {
  const { env, state } = loadPlanEnv();
  const evtHandle = 4 * U32 + 9;
  const otherHandle = 4 * U32 + 11;
  const evtProxy = {};
  const otherProxy = {};
  env.__ksOurV8.set(evtProxy, evtHandle);
  env.__ksOurV8.set(otherProxy, otherHandle);
  env.__ks_v8_key_set(1, "id");
  const idKey = internKeyId(env, "id");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 5;
  };
  assert.equal(
    env.__ksBridgeTrapGet(targetForHandle(env, evtHandle), "id", undefined),
    5,
  );
  assert.equal(
    env.__ksBridgeTrapGet(targetForHandle(env, otherHandle), "id", undefined),
    5,
  );
  assert.equal(env.__ksBoaLease.get(evtHandle).flags[idKey], 1);
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 4 | 8,
    regCount: 7,
    props: [1],
    consts: [1],
    envHandle: evtHandle,
    steps: [
      [0, 0, 0, 0],
      [5, 1, 0, 0],
      [24, 2, 0, 1],
      [0, 3, 1, 0],
      [8, 4, 0, 0],
      [35, 5, 4, 3],
      [33, 2, 9, 0],
      [2, 6, 0, 0],
      [11, 5, 5, 6],
      [37, 0, 5, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  const run = (args, ep = epoch) =>
    env.__ksRunSmallPlan(
      plan,
      0,
      args[0],
      args[1],
      args[2],
      args[3],
      args[4],
      args.length,
      ep,
    );
  assert.equal(run([evtProxy, 3]), 16);
  assert.equal(run([otherProxy, 3]), 15);
  assert.equal(run([{}, 3]), env.__ksPlanBail);
  assert.equal(run([evtProxy, "3"]), env.__ksPlanBail);
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  assert.equal(run([evtProxy, 3], epoch + 1), env.__ksPlanBail);
});

test("small plan imul uses captured Math.imul across page overwrites", () => {
  const { env, state } = loadPlanEnv();
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 8,
    regCount: 3,
    steps: [
      [0, 0, 0, 0],
      [0, 1, 1, 0],
      [35, 2, 0, 1],
      [37, 0, 2, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  const run = (x, y, ep = epoch) =>
    env.__ksRunSmallPlan(
      plan,
      0,
      x,
      y,
      undefined,
      undefined,
      undefined,
      2,
      ep,
    );
  assert.equal(run(7, 6), 42);
  const saved = Math.imul;
  const base = state.planOffset >>> 2;
  try {
    Math.imul = () => -1;
    assert.equal(run(7, 6), 42);
    state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
    assert.equal(run(7, 6, epoch + 1), 42);
    state.memory[base + 171] = 0;
    assert.equal(run(7, 6, epoch + 1), env.__ksPlanBail);
    assert.equal(env.__ksPlanShouldRetry(plan), false);
  } finally {
    Math.imul = saved;
  }
});

test("call dispatch serves exported plans after the second call without wasm crossings", () => {
  let state;
  let exports = 0;
  const loaded = loadBridgePreamble({
    rawWasm: {
      ks_bridge_plan_buf_ptr: () => state.planOffset,
      ks_bridge_export_fn_plan: (h) => {
        exports += 1;
        writeSmallPlan(state, {
          regCount: 7,
          consts: [3, 1, 0],
          steps: [
            [0, 0, 0, 0],
            [2, 1, 0, 0],
            [13, 2, 0, 1],
            [2, 3, 1, 0],
            [11, 4, 2, 3],
            [2, 5, 2, 0],
            [15, 6, 4, 5],
            [37, 0, 6, 0],
          ],
        });
        return h === 5 ? 1 : 0;
      },
    },
  });
  state = loaded.state;
  const { env } = loaded;
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  let crossings = 0;
  state.fns.callS1 = (_h, _tags, _thisNum, a0) => {
    crossings += 1;
    return a0 + 100;
  };
  assert.equal(callDispatch.c1(5, undefined, 5), 105);
  assert.equal(exports, 0);
  assert.equal(callDispatch.c1(5, undefined, 5), 105);
  assert.equal(exports, 1);
  assert.equal(crossings, 2);
  assert.equal(callDispatch.c1(5, undefined, 5), 16);
  assert.equal(exports, 1);
  assert.equal(crossings, 2);
});

test("v8-to-boa accessor get serves an exported plan after the first crossing", () => {
  let mockState;
  let exports = 0;
  const { env, state } = loadPlanEnv({
    ks_bridge_export_acc_plan: (handle, keyId, isSetter) => {
      exports += 1;
      writeSmallPlan(mockState, {
        regCount: 1,
        consts: [42],
        steps: [
          [2, 0, 0, 0],
          [37, 0, 0, 0],
        ],
      });
      return handle === 31 && keyId > 0 && isSetter === 0 ? 1 : 0;
    },
  });
  mockState = state;
  const handle = 31;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(1, "x");
  const xKey = internKeyId(env, "x");
  let crossings = 0;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1024 | 32);
    return 10;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "x", undefined), 10);
  assert.equal(crossings, 1);
  assert.equal(exports, 1);
  let lease = env.__ksBoaLease.get(handle);
  assert.ok(lease);
  assert.equal(lease.flags[xKey] & 128, 128);
  assert.equal(typeof lease.accGet[xKey], "object");
  assert.equal(env.__ksBridgeTrapGet(shell, "x", undefined), 42);
  assert.equal(crossings, 1);
  assert.equal(exports, 1);
  lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.flags[xKey] & 128, 128);
});

test("small plan ENV_IMMUTABLE survives V8 lease epoch bump and follows PLAN_EPOCH", () => {
  const { env, state } = loadPlanEnv();
  const evtHandle = 4 * U32 + 9;
  const evtProxy = {};
  env.__ksOurV8.set(evtProxy, evtHandle);
  env.__ks_v8_key_set(1, "id");
  const idKey = internKeyId(env, "id");
  const epoch = state.memory[LEASE_EPOCH_IDX];
  const base = state.planOffset >>> 2;
  writeSmallPlan(state, {
    flags: 4 | 8 | 32,
    regCount: 6,
    props: [1],
    consts: [2],
    envHandle: evtHandle,
    steps: [
      [0, 0, 0, 0],
      [5, 1, 0, 0],
      [8, 2, 0, 0],
      [2, 3, 0, 0],
      [35, 4, 2, 3],
      [37, 0, 4, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  assert.equal(plan.planEpoch, 1);
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1);
    return 5;
  };
  assert.equal(env.__ksBridgeTrapGet(targetForHandle(env, evtHandle), "id", undefined), 5);
  assert.equal(env.__ksBoaLease.get(evtHandle).flags[idKey], 1);
  const run = (args, ep) =>
    env.__ksRunSmallPlan(
      plan,
      0,
      args[0],
      args[1],
      args[2],
      args[3],
      args[4],
      args.length,
      ep,
    );
  assert.equal(run([evtProxy, 3], epoch + 1), 10);
  state.memory[base + 170] = 2;
  assert.equal(run([evtProxy, 3], epoch + 1), env.__ksPlanBail);
});

test("small plan decode registers interned keys and refreshes memory after register", () => {
  let stateRef;
  const registered = [];
  let swapOnNext = false;
  const { env, state } = loadPlanEnv({
    ks_bridge_register_boa_key: (jsKeyId, boaKeyId) => {
      registered.push([jsKeyId, boaKeyId]);
      if (swapOnNext) {
        swapOnNext = false;
        const old = stateRef.memory;
        const next = new Uint32Array(old.length);
        next.set(old);
        stateRef.memory = next;
        old.fill(0);
      }
    },
  });
  stateRef = state;
  const epoch = state.memory[LEASE_EPOCH_IDX];
  env.__ksBoaKeys[5] = "freshKey";
  swapOnNext = true;
  writeSmallPlan(state, {
    regCount: 1,
    props: [5],
    consts: [7],
    steps: [
      [2, 0, 0, 0],
      [37, 0, 0, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  const freshKey = env.__ksKeyIdObj.freshKey;
  assert.ok(freshKey > 0);
  assert.deepEqual(registered, [[freshKey, 5]]);
  assert.equal(plan.propNames[0], "freshKey");
  assert.equal(plan.propKeyIds[0], freshKey);
  assert.equal(env.__ksInternKey("freshKey"), freshKey);
  const run = (p) =>
    env.__ksRunSmallPlan(p, 0, undefined, undefined, undefined, undefined, undefined, 0, epoch);
  assert.equal(run(plan), 7);

  env.__ksBoaKeys[6] = "envFresh";
  const envHandle = 5 * U32 + 3;
  swapOnNext = true;
  writeSmallPlan(state, {
    flags: 4 | 16,
    regCount: 2,
    props: [5],
    envHandle,
    envProps: [
      { boaKeyId: 6, tag: 6, writable: true, w2: 9 },
      { boaKeyId: 5, tag: 6, writable: true, w2: 8 },
    ],
    steps: [
      [5, 0, 0, 0],
      [8, 1, 0, 0],
      [37, 0, 1, 0],
    ],
  });
  const envPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(envPlan);
  const envFreshKey = env.__ksKeyIdObj.envFresh;
  assert.ok(envFreshKey > 0);
  assert.deepEqual(registered, [
    [freshKey, 5],
    [envFreshKey, 6],
  ]);
  const lease = env.__ksBoaLease.get(envHandle);
  assert.ok(lease);
  assert.equal(lease.flags[envFreshKey], 5);
  assert.equal(lease.vals[envFreshKey], 9);
  assert.equal(run(envPlan), 8);
});

test("USES_MATH bail does not re-export the plan after MATH_IMUL_OK flips", () => {
  let state;
  let exports = 0;
  const loaded = loadBridgePreamble({
    rawWasm: {
      ks_bridge_plan_buf_ptr: () => state.planOffset,
      ks_bridge_export_fn_plan: (h) => {
        exports += 1;
        writeSmallPlan(state, {
          flags: 8,
          regCount: 3,
          steps: [
            [0, 0, 0, 0],
            [0, 1, 1, 0],
            [35, 2, 0, 1],
            [37, 0, 2, 0],
          ],
        });
        return h === 5 ? 1 : 0;
      },
    },
  });
  state = loaded.state;
  const { env } = loaded;
  const [callDispatch] = env.__ks_bridge_tramp_shims();
  let crossings = 0;
  state.fns.callS2 = (_h, _tags, _thisNum, a0, a1) => {
    crossings += 1;
    return a0 * a1 + 1000;
  };
  const base = state.planOffset >>> 2;
  assert.equal(callDispatch.c2(5, undefined, 7, 6), 1042);
  assert.equal(exports, 0);
  assert.equal(callDispatch.c2(5, undefined, 7, 6), 1042);
  assert.equal(exports, 1);
  assert.equal(callDispatch.c2(5, undefined, 7, 6), 42);
  assert.equal(crossings, 2);
  const plan = env.__ksJsPlans.get(5);
  assert.equal(typeof plan, "object");
  assert.equal(env.__ksPlanShouldRetry(plan), false);
  state.memory[base + 171] = 0;
  assert.equal(env.__ksPlanShouldRetry(plan), false);
  assert.equal(callDispatch.c2(5, undefined, 7, 6), 1042);
  assert.equal(exports, 1);
  assert.equal(crossings, 3);
  assert.equal(callDispatch.c2(5, undefined, 7, 6), 1042);
  assert.equal(exports, 1);
  assert.equal(crossings, 4);
});

test("USES_THIS plan with env props hydrates recvHandle lease without V8 reads", () => {
  let state;
  let exports = 0;
  const loaded = loadBridgePreamble({
    rawWasm: {
      ks_bridge_plan_buf_ptr: () => state.planOffset,
      ks_bridge_export_fn_plan: (h, rh) => {
        exports += 1;
        writeSmallPlan(state, {
          flags: 1 | 16,
          regCount: 2,
          props: [9],
          envHandle: rh,
          envProps: [{ boaKeyId: 9, tag: 6, writable: true, w2: 42 }],
          steps: [
            [1, 0, 0, 0],
            [36, 1, 0, 0],
            [37, 0, 1, 0],
          ],
        });
        return h === 11 ? 1 : 0;
      },
    },
  });
  state = loaded.state;
  const { env } = loaded;
  const md = env.__ks_bridge_tramp_shims()[2];
  env.__ks_v8_key_set(9, "seed");
  let crossings = 0;
  state.fns.methodS0 = () => {
    crossings += 1;
    return 5;
  };
  const fh = 11;
  const rh = 6 * U32 + 2;
  assert.equal(md.m0(fh, rh, undefined), 5);
  assert.equal(exports, 0);
  assert.equal(md.m0(fh, rh, undefined), 5);
  assert.equal(exports, 1);
  assert.equal(md.m0(fh, rh, undefined), 42);
  assert.equal(crossings, 2);
  const lease = env.__ksBoaLease.get(rh);
  assert.ok(lease);
  assert.equal(lease.epoch, state.memory[LEASE_EPOCH_IDX]);
  assert.equal(lease.flags[internKeyId(env, "seed")], 5);
  assert.equal(state.calls.some((c) => c.name === "shimGetId"), false);
});

test("WeakRef deref uses the captured intrinsic after prototype tampering", () => {
  const { env } = loadBridgePreamble();
  const value = {};
  const ref = env.__ks_v8_boa_slot_set(41, value);
  assert.ok(ref instanceof WeakRef);
  assert.equal(Object.getPrototypeOf(ref), WeakRef.prototype);
  const saved = WeakRef.prototype.deref;
  try {
    WeakRef.prototype.deref = () => {
      throw new Error("polluted");
    };
    assert.equal(env.__ks_v8_boa_slot_deref(41), value);
  } finally {
    WeakRef.prototype.deref = saved;
  }
});

test("pure numeric plans run without tags and preserve booleans and string bailout", () => {
  const { env, state } = loadPlanEnv();
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    regCount: 5,
    consts: [7, 3],
    steps: [
      [0, 0, 0, 0],
      [0, 1, 1, 0],
      [13, 2, 0, 1],
      [2, 3, 0, 0],
      [11, 4, 2, 3],
      [37, 0, 4, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  assert.equal(plan.defInit, true);
  assert.equal(plan.pureNum, true);
  assert.equal(plan.maxArg, 1);
  const run = (x, y, argc = 2) =>
    env.__ksRunSmallPlan(plan, 0, x, y, undefined, undefined, undefined, argc, epoch);
  assert.equal(run(4, 5), 27);
  assert.equal(run(2.5, 4), 17);
  assert.equal(run("4", 5), env.__ksPlanBail);
  assert.equal(run(4, "5"), env.__ksPlanBail);
  assert.equal(run(4, 5, 1), env.__ksPlanBail);

  writeSmallPlan(state, {
    regCount: 3,
    consts: [1],
    steps: [
      [0, 0, 0, 0],
      [2, 1, 0, 0],
      [28, 2, 0, 1],
      [37, 0, 2, 0],
    ],
  });
  const cmp = env.__ksDecodeSmallPlan(epoch);
  assert.ok(cmp);
  assert.equal(cmp.pureNum, true);
  assert.equal(cmp.retBool, true);
  const runCmp = (x) =>
    env.__ksRunSmallPlan(cmp, 0, x, undefined, undefined, undefined, undefined, 1, epoch);
  assert.equal(runCmp(2), false);
  assert.equal(runCmp(0), true);

  writeSmallPlan(state, {
    regCount: 3,
    consts: [2],
    steps: [
      [0, 0, 0, 0],
      [7, 1, 0, 0],
      [33, 1, 4, 0],
      [37, 0, 1, 0],
      [37, 0, 2, 0],
    ],
  });
  const jump = env.__ksDecodeSmallPlan(epoch);
  assert.ok(jump);
  assert.equal(jump.defInit, false);
  assert.equal(jump.pureNum, false);
});

test("2-key class instances pack writable data siblings and reject accessors or proxies", () => {
  const { env, state } = loadBridgePreamble();
  class Pair {
    constructor() {
      this.a = 1;
      this.b = 2;
    }
  }
  const packIdx = state.constructPackOffset >>> 2;
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_mirror_set(0, new Pair());
  assert.equal(env.__ks_v8_get_id_lease(0, 1), 1);
  const word = state.memory[packIdx];
  assert.equal(word >>> 31, 1);
  assert.equal(word & 0x7fffffff, 1);
  assert.equal(state.memory[packIdx + 1], 2);
  assert.equal(state.memory[packIdx + 2] & 15, 4);
  assert.equal(state.memory[packIdx + 29], 0);
  assert.equal(state.memory[packIdx + 30], 1);

  state.memory[packIdx] = 0;
  let reads = 0;
  class WithGetter {
    constructor() {
      this.a = 3;
      Object.defineProperty(this, "b", {
        enumerable: true,
        configurable: true,
        get() {
          reads += 1;
          return 4;
        },
      });
    }
  }
  env.__ks_v8_mirror_set(1, new WithGetter());
  assert.equal(env.__ks_v8_get_id_lease(1, 1), 3);
  assert.equal(state.memory[packIdx], 0);
  assert.equal(reads, 0);

  state.memory[packIdx] = 0;
  const fixed = new Pair();
  Object.defineProperty(fixed, "b", {
    value: 9,
    writable: false,
    enumerable: true,
    configurable: true,
  });
  env.__ks_v8_mirror_set(2, fixed);
  assert.equal(env.__ks_v8_get_id_lease(2, 1), 1);
  assert.equal(state.memory[packIdx], 0);

  state.memory[packIdx] = 0;
  const proxy = new env.__ksProxyWrapper(new Pair(), {});
  env.__ks_v8_mirror_set(3, proxy);
  assert.equal(env.__ks_v8_get_id_lease(3, 1), 0);
  assert.equal(state.memory[packIdx], 0);
});

test("fast2 lazy constructor serves writes, method plans, delete and call dispatch", () => {
  let mockState;
  let exportCalls = 0;
  let materializeCalls = 0;
  const writes = [];
  let constructCrossings = 0;
  let methodCrossings = 0;
  const realHandle = 77;
  const materializeSlot = 32;
  const ctorHandle = 42;
  const totalFn = 7;
  const loaded = loadPlanEnv({
    ks_bridge_export_ctor_plan: (h) => {
      exportCalls += 1;
      if (h !== ctorHandle) return 0;
      writeCtorPlan(mockState, {
        regCount: 4,
        flags: 64,
        protoSlot: 9,
        props: [1, 2],
        methods: [{ boaKeyId: 3, fnHandle: totalFn }],
        steps: [
          [0, 0, 0, 0],
          [0, 1, 1, 0],
          [1, 2, 0, 0],
          [9, 2, 0, 0],
          [9, 2, 1, 1],
          [37, 0, 255, 0],
        ],
      });
      return 1;
    },
    ks_bridge_materialize_ctor: (h) => {
      materializeCalls += 1;
      assert.equal(h, ctorHandle);
      mockState.memory[V8_META_IDX] = materializeSlot;
      mockState.memory[V8_META_IDX + 1] = 0;
      return realHandle;
    },
  });
  const { env, state } = loaded;
  mockState = state;
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  const protoObj = { protoMarker: true };
  env.__ks_v8_boa_slot_set(9, protoObj);
  state.fns.constructS2 = () => {
    constructCrossings += 1;
    return 123;
  };
  state.fns.shimSetId = (handle, keyId, tag, val) => {
    writes.push([handle, keyId, tag, val]);
    return 1;
  };
  state.fns.methodS0 = (fh, rh, thisTag, thisNum) => {
    methodCrossings += 1;
    return 0;
  };
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 1,
    regCount: 4,
    props: [1, 2],
    steps: [
      [1, 0, 0, 0],
      [36, 1, 0, 0],
      [36, 2, 1, 0],
      [11, 3, 1, 2],
      [37, 0, 3, 0],
    ],
  });
  const totalPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(totalPlan);
  env.__ksJsPlans.set(totalFn, totalPlan);
  const deleteCalls = [];
  env.__ks_bridge_set_handler({
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
    has: env.__ksBridgeTrapHas,
    ownKeys: env.__ksBridgeTrapOwnKeys,
    getOwnPropertyDescriptor: env.__ksBridgeTrapGetOwnPropertyDescriptor,
    getPrototypeOf: env.__ksBridgeTrapGetPrototypeOf,
    deleteProperty: (target, key) => {
      deleteCalls.push([env.__ksTargetHandles.get(target), key]);
      return true;
    },
  });
  const constructDispatch = env.__ks_bridge_tramp_shims()[1];
  const callDispatch = env.__ks_bridge_tramp_shims()[0];
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(exportCalls, 0);
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(exportCalls, 1);
  const ctorPlan = env.__ksJsCtorPlans.get(ctorHandle);
  assert.equal(ctorPlan.fast2, true);
  assert.equal(ctorPlan.fast2Arg0, 0);
  assert.equal(ctorPlan.fast2Arg1, 1);

  const inst = constructDispatch.c2(ctorHandle, 5, 6);
  assert.equal(typeof inst, "object");
  assert.equal(inst.a, 5);
  assert.equal(inst.b, 6);
  assert.equal(materializeCalls, 0);
  inst.a = 99;
  assert.equal(inst.a, 99);
  assert.equal(materializeCalls, 0);
  assert.equal(inst.total(), 105);
  assert.equal(methodCrossings, 0);
  assert.equal(materializeCalls, 0);
  assert.deepEqual(Object.keys(inst), ["a", "b"]);
  assert.equal(Object.getPrototypeOf(inst), protoObj);
  assert.equal(writes.length, 0);
  assert.equal(deleteCalls.length, 0);

  state.fns.callS1 = (h, tags, thisNum, a0Num) => [h, tags, thisNum, a0Num];
  const deleteInst = constructDispatch.c2(ctorHandle, 8, 9);
  assert.equal(deleteInst.b, 9);
  assert.equal(materializeCalls, 0);
  assert.equal(delete deleteInst.a, true);
  assert.equal(materializeCalls, 1);
  assert.deepEqual(deleteCalls, [[realHandle, "a"]]);
  assert.equal(deleteInst.b, 9);
  assert.equal(materializeCalls, 1);
  assert.equal(env.__ksOurV8.get(deleteInst), realHandle);
  assert.deepEqual(callDispatch.c1(5, undefined, deleteInst), [5, 160, 0, realHandle]);

  const deleteInst2 = constructDispatch.c2(ctorHandle, 10, 11);
  assert.equal(delete deleteInst2.a, true);
  assert.equal(materializeCalls, 2);
  assert.ok(env.__ksOurV8.get(deleteInst2) < 0);
  assert.deepEqual(callDispatch.c1(5, undefined, deleteInst2), [5, 160, 0, realHandle]);
  assert.equal(materializeCalls, 2);
  assert.equal(env.__ksOurV8.get(deleteInst2), realHandle);
  assert.equal(deleteInst2.b, 11);
  assert.equal(constructCrossings, 2);
});

test("512-byte ASCII encode and decode use direct JS loops and reject wide strings", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  const text = "a\0Z~".repeat(75);
  assert.equal(text.length, 300);
  assert.equal(env.__ks_str_to_ascii_buf(text), 300);
  assert.equal(
    new TextDecoder().decode(
      new Uint8Array(state.memory.buffer, state.stringOffset + 2048, 300),
    ),
    text,
  );
  assert.equal(env.__ks_str_from_ascii_buf(300), text);
  const boundary = "xy".repeat(256);
  assert.equal(boundary.length, 512);
  assert.equal(env.__ks_str_to_ascii_buf(boundary), 512);
  assert.equal(env.__ks_str_from_ascii_buf(512), boundary);
  const wideMid = "a".repeat(150) + "é" + "b".repeat(149);
  assert.equal(wideMid.length, 300);
  assert.equal(env.__ks_str_to_ascii_buf(wideMid), 0);
  const wideEnd = "a".repeat(511) + "é";
  assert.equal(env.__ks_str_to_ascii_buf(wideEnd), 0);
});

test("lazy class constructor plans construct in JS and materialize on escape", () => {
  let mockState;
  let exportCalls = 0;
  let materializeCalls = 0;
  const writes = [];
  let constructCrossings = 0;
  let methodCrossings = 0;
  const realHandle = 77;
  const materializeSlot = 32;
  const ctorHandle = 42;
  const totalFn = 7;
  const otherFn = 8;
  const loaded = loadPlanEnv({
    ks_bridge_export_ctor_plan: (h) => {
      exportCalls += 1;
      if (h !== ctorHandle) return 0;
      writeCtorPlan(mockState, {
        regCount: 3,
        flags: 64,
        protoSlot: 9,
        props: [1, 2],
        methods: [
          { boaKeyId: 3, fnHandle: totalFn },
          { boaKeyId: 4, fnHandle: otherFn },
        ],
        steps: [
          [0, 0, 0, 0],
          [1, 1, 0, 0],
          [9, 1, 0, 0],
          [0, 2, 1, 0],
          [9, 1, 1, 2],
          [37, 0, 255, 0],
        ],
      });
      return 1;
    },
    ks_bridge_materialize_ctor: (h) => {
      materializeCalls += 1;
      assert.equal(h, ctorHandle);
      mockState.memory[V8_META_IDX] = materializeSlot;
      mockState.memory[V8_META_IDX + 1] = 0;
      return realHandle;
    },
  });
  const { env, state } = loaded;
  mockState = state;
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  env.__ks_v8_key_set(4, "other");
  const protoObj = { protoMarker: true };
  env.__ks_v8_boa_slot_set(9, protoObj);
  state.fns.constructS2 = () => {
    constructCrossings += 1;
    return 123;
  };
  state.fns.shimSetId = (handle, keyId, tag, val) => {
    writes.push([handle, keyId, tag, val]);
    return 1;
  };
  state.fns.methodS0 = (fh, rh, thisTag, thisNum) => {
    methodCrossings += 1;
    return fh === otherFn ? [rh, thisTag, thisNum] : 0;
  };
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 1,
    regCount: 4,
    props: [1, 2],
    steps: [
      [1, 0, 0, 0],
      [36, 1, 0, 0],
      [36, 2, 1, 0],
      [11, 3, 1, 2],
      [37, 0, 3, 0],
    ],
  });
  const totalPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(totalPlan);
  env.__ksJsPlans.set(totalFn, totalPlan);
  const deleteCalls = [];
  env.__ks_bridge_set_handler({
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
    has: env.__ksBridgeTrapHas,
    ownKeys: env.__ksBridgeTrapOwnKeys,
    getOwnPropertyDescriptor: env.__ksBridgeTrapGetOwnPropertyDescriptor,
    getPrototypeOf: env.__ksBridgeTrapGetPrototypeOf,
    deleteProperty: (target, key) => {
      deleteCalls.push([env.__ksTargetHandles.get(target), key]);
      return true;
    },
  });
  const constructDispatch = env.__ks_bridge_tramp_shims()[1];
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(constructCrossings, 1);
  assert.equal(exportCalls, 0);
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(constructCrossings, 2);
  assert.equal(exportCalls, 1);

  const inst = constructDispatch.c2(ctorHandle, 5, 6);
  assert.equal(constructCrossings, 2);
  assert.equal(typeof inst, "object");
  assert.equal(inst.a, 5);
  assert.equal(inst.b, 6);
  assert.equal(inst.total(), 11);
  assert.equal(methodCrossings, 0);
  assert.equal(Object.getPrototypeOf(inst), protoObj);
  assert.deepEqual(Object.keys(inst), ["a", "b"]);
  assert.equal(writes.length, 0);
  assert.equal(materializeCalls, 0);

  const other = inst.other();
  assert.equal(materializeCalls, 1);
  assert.equal(methodCrossings, 1);
  assert.deepEqual(other, [realHandle, 10, realHandle]);
  assert.equal(env.__ksOurV8.get(inst), realHandle);
  const keyA = env.__ksKeyIdObj.a;
  const keyB = env.__ksKeyIdObj.b;
  assert.equal(writes.length, 2);
  assert.deepEqual(
    writes.slice().sort((x, y) => x[1] - y[1]),
    [
      [realHandle, keyA, 4, 5],
      [realHandle, keyB, 4, 6],
    ].sort((x, y) => x[1] - y[1]),
  );
  assert.equal(inst.a, 5);

  const deleteInst = constructDispatch.c2(ctorHandle, 8, 9);
  assert.equal(typeof deleteInst, "object");
  assert.equal(deleteInst.a, 8);
  assert.equal(materializeCalls, 1);
  assert.equal(delete deleteInst.a, true);
  assert.equal(materializeCalls, 2);
  assert.deepEqual(deleteCalls, [[realHandle, "a"]]);

  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  const crossingsBefore = constructCrossings;
  assert.equal(constructDispatch.c2(ctorHandle, 2, 3), 123);
  assert.equal(constructCrossings, crossingsBefore + 1);
  const inst2 = constructDispatch.c2(ctorHandle, 2, 3);
  assert.equal(constructCrossings, crossingsBefore + 1);
  assert.equal(typeof inst2, "object");
  assert.equal(inst2.a, 2);
  assert.equal(inst2.total(), 5);

  const callDispatch = env.__ks_bridge_tramp_shims()[0];
  state.fns.callS1 = (h, tags, thisNum, a0Num) => [h, tags, thisNum, a0Num];
  const inst3 = constructDispatch.c2(ctorHandle, 11, 12);
  assert.equal(typeof inst3, "object");
  assert.equal(materializeCalls, 2);
  const called = callDispatch.c1(5, undefined, inst3);
  assert.equal(materializeCalls, 3);
  assert.deepEqual(called, [5, 160, 0, realHandle]);
  assert.equal(env.__ksOurV8.get(inst3), realHandle);

  const inst4 = constructDispatch.c2(ctorHandle, 4, 5);
  assert.equal(typeof inst4, "object");
  assert.equal(materializeCalls, 3);
  const planBase = state.planOffset >>> 2;
  state.memory[planBase + 170] = ((state.memory[planBase + 170] + 1) >>> 0) || 1;
  const crossingsBeforePlanBump = constructCrossings;
  assert.equal(constructDispatch.c2(ctorHandle, 1, 2), 123);
  assert.equal(constructCrossings, crossingsBeforePlanBump + 1);
  assert.equal(inst4.a, 4);
  assert.equal(materializeCalls, 3);
  Object.getPrototypeOf(inst4);
  assert.equal(materializeCalls, 4);
});

test("lazy instance traps use direct names, reject foreign receivers and materialize unwrap key", () => {
  let mockState;
  let materializeCalls = 0;
  const writes = [];
  const ctorHandle = 42;
  const realHandle = 77;
  const materializeSlot = 32;
  const loaded = loadPlanEnv({
    ks_bridge_export_ctor_plan: (h) => {
      if (h !== ctorHandle) return 0;
      writeCtorPlan(mockState, {
        regCount: 3,
        flags: 64,
        protoSlot: 9,
        props: [1, 2],
        steps: [
          [0, 0, 0, 0],
          [1, 1, 0, 0],
          [9, 1, 0, 0],
          [0, 2, 1, 0],
          [9, 1, 1, 2],
          [37, 0, 255, 0],
        ],
      });
      return 1;
    },
    ks_bridge_materialize_ctor: (h) => {
      materializeCalls += 1;
      assert.equal(h, ctorHandle);
      mockState.memory[V8_META_IDX] = materializeSlot;
      mockState.memory[V8_META_IDX + 1] = 0;
      return realHandle;
    },
  });
  const { env, state } = loaded;
  mockState = state;
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_boa_slot_set(9, { protoMarker: true });
  state.fns.constructS2 = () => 123;
  state.fns.shimSetId = (handle, keyId, tag, val) => {
    writes.push([handle, keyId, tag, val]);
    return 1;
  };
  state.fns.shimGet = () => 99;
  const setCalls = [];
  state.fns.shimSet = (...args) => {
    setCalls.push(args);
    return true;
  };
  const constructDispatch = env.__ks_bridge_tramp_shims()[1];
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);

  const lazyA = constructDispatch.c2(ctorHandle, 5, 6);
  assert.equal(typeof lazyA, "object");
  const lzA = lazyA[env.__ksLazyPeekSym];
  assert.ok(lzA);
  assert.equal(lzA.target[env.__ksShellSelf], lazyA);
  assert.equal(lazyA.a, 5);
  assert.equal(lazyA.b, 6);
  assert.equal(materializeCalls, 0);
  lazyA.a = 8;
  assert.equal(lazyA.a, 8);
  assert.equal(lazyA.b, 6);
  assert.equal(materializeCalls, 0);
  assert.equal(writes.length, 0);

  const child = Object.create(lazyA);
  assert.equal(child.a, 99);
  assert.equal(materializeCalls, 1);
  assert.equal(lzA.v0, 8);
  assert.equal(lzA.handle, realHandle);
  assert.ok(env.__ksOurV8.get(lazyA) < 0);
  assert.equal(env.__ksMaterializeProxy(lazyA), realHandle);
  assert.equal(env.__ksOurV8.get(lazyA), realHandle);
  assert.equal(env.__ksMaterializeProxy(lazyA), realHandle);
  assert.equal(materializeCalls, 1);
  assert.equal(lazyA.a, 8);
  assert.equal(materializeCalls, 1);
  assert.equal(lzA.target[env.__ksShellSelf], lazyA);
  assert.deepEqual(writes, [
    [realHandle, internKeyId(env, "a"), 4, 8],
    [realHandle, internKeyId(env, "b"), 4, 6],
  ]);

  const lazyC = constructDispatch.c2(ctorHandle, 3, 4);
  assert.equal(lazyC.__ks_boa_handle_unwrap_7f2a__, realHandle);
  assert.equal(materializeCalls, 2);
  assert.equal(lazyC[env.__ksLazyPeekSym].handle, realHandle);
  assert.equal(env.__ksMaterializeProxy(lazyC), realHandle);
  assert.equal(materializeCalls, 2);

  const lazyB = constructDispatch.c2(ctorHandle, 1, 2);
  const lzB = lazyB[env.__ksLazyPeekSym];
  assert.equal(lazyB.a, 1);
  assert.equal(materializeCalls, 2);
  const foreign = {};
  assert.equal(Reflect.set(lazyB, "a", 12, foreign), true);
  assert.equal(materializeCalls, 3);
  assert.equal(lzB.v0, 1);
  assert.equal(setCalls.length, 1);
  assert.equal(setCalls[0][0], realHandle);
  assert.equal(setCalls[0][2] & 2, 2);
  assert.equal(setCalls[0][7], foreign);
});

test("lazy class own magic-named prop never shadows handle unwrap", () => {
  const magic = "__ks_boa_handle_unwrap_7f2a__";
  let mockState;
  let materializeCalls = 0;
  const ctorHandle = 43;
  const realHandle = 78;
  const materializeSlot = 33;
  const loaded = loadPlanEnv({
    ks_bridge_export_ctor_plan: (h) => {
      if (h !== ctorHandle) return 0;
      writeCtorPlan(mockState, {
        regCount: 3,
        flags: 64,
        protoSlot: 9,
        props: [1],
        steps: [
          [0, 0, 0, 0],
          [1, 1, 0, 0],
          [9, 1, 0, 0],
          [37, 0, 255, 0],
        ],
      });
      return 1;
    },
    ks_bridge_materialize_ctor: (h) => {
      materializeCalls += 1;
      assert.equal(h, ctorHandle);
      mockState.memory[V8_META_IDX] = materializeSlot;
      mockState.memory[V8_META_IDX + 1] = 0;
      return realHandle;
    },
  });
  const { env, state } = loaded;
  mockState = state;
  env.__ks_v8_key_set(1, magic);
  env.__ks_v8_boa_slot_set(9, { protoMarker: true });
  state.fns.constructS2 = () => 123;
  state.fns.shimSetId = () => 1;
  state.fns.shimSet = () => true;
  const constructDispatch = env.__ks_bridge_tramp_shims()[1];
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);

  const inst = constructDispatch.c2(ctorHandle, 5, 6);
  const lz = inst[env.__ksLazyPeekSym];
  assert.equal(lz.mask, 1);
  assert.equal(lz.v0, 5);
  assert.equal(inst[magic], realHandle);
  assert.equal(materializeCalls, 1);
  assert.equal(env.__ksMaterializeProxy(inst), realHandle);
  assert.equal(materializeCalls, 1);

  const inst2 = constructDispatch.c2(ctorHandle, 7, 8);
  const lz2 = inst2[env.__ksLazyPeekSym];
  assert.equal(lz2.v0, 7);
  assert.equal(Reflect.set(inst2, magic, 9), true);
  assert.equal(materializeCalls, 2);
  assert.equal(lz2.v0, 7);
  assert.equal(inst2[magic], realHandle);
});

test("lazy constructor fields, method plan, escape and materializeProxy are idempotent", () => {
  let mockState;
  let materializeCalls = 0;
  let methodCrossings = 0;
  const writes = [];
  const ctorHandle = 44;
  const realHandle = 79;
  const materializeSlot = 34;
  const totalFn = 9;
  const loaded = loadPlanEnv({
    ks_bridge_export_ctor_plan: (h) => {
      if (h !== ctorHandle) return 0;
      writeCtorPlan(mockState, {
        regCount: 3,
        flags: 64,
        protoSlot: 9,
        props: [1, 2],
        methods: [{ boaKeyId: 3, fnHandle: totalFn }],
        steps: [
          [0, 0, 0, 0],
          [1, 1, 0, 0],
          [9, 1, 0, 0],
          [0, 2, 1, 0],
          [9, 1, 1, 2],
          [37, 0, 255, 0],
        ],
      });
      return 1;
    },
    ks_bridge_materialize_ctor: (h) => {
      materializeCalls += 1;
      assert.equal(h, ctorHandle);
      mockState.memory[V8_META_IDX] = materializeSlot;
      mockState.memory[V8_META_IDX + 1] = 0;
      return realHandle;
    },
  });
  const { env, state } = loaded;
  mockState = state;
  env.__ks_v8_key_set(1, "a");
  env.__ks_v8_key_set(2, "b");
  env.__ks_v8_key_set(3, "total");
  env.__ks_v8_boa_slot_set(9, { protoMarker: true });
  state.fns.constructS2 = () => 123;
  state.fns.shimSetId = (handle, keyId, tag, val) => {
    writes.push([handle, keyId, tag, val]);
    return 1;
  };
  state.fns.methodS0 = () => {
    methodCrossings += 1;
    return 0;
  };
  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 1,
    regCount: 4,
    props: [1, 2],
    steps: [
      [1, 0, 0, 0],
      [36, 1, 0, 0],
      [36, 2, 1, 0],
      [11, 3, 1, 2],
      [37, 0, 3, 0],
    ],
  });
  const totalPlan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(totalPlan);
  env.__ksJsPlans.set(totalFn, totalPlan);
  const constructDispatch = env.__ks_bridge_tramp_shims()[1];
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  assert.equal(constructDispatch.c2(ctorHandle, 5, 6), 123);
  const inst = constructDispatch.c2(ctorHandle, 5, 6);
  const lz = inst[env.__ksLazyPeekSym];
  assert.ok(lz);
  assert.equal(lz.handle, env.__ksOurV8.get(inst));
  assert.equal(lz.target[env.__ksShellSelf], inst);
  assert.equal(inst.a, 5);
  assert.equal(inst.b, 6);
  inst.a = 8;
  assert.equal(inst.a, 8);
  assert.equal(inst.b, 6);
  assert.equal(inst.total(), 14);
  assert.equal(methodCrossings, 0);
  assert.equal(materializeCalls, 0);
  assert.equal(writes.length, 0);
  assert.deepEqual(Object.keys(inst), ["a", "b"]);
  assert.equal(Object.getOwnPropertySymbols(inst).length, 0);
  assert.equal(env.__ksMaterializeProxy(inst), realHandle);
  assert.equal(materializeCalls, 1);
  assert.equal(inst.a, 8);
  assert.equal(inst.b, 6);
  assert.equal(lz.handle, realHandle);
  assert.equal(env.__ksMaterializeProxy(inst), realHandle);
  assert.equal(materializeCalls, 1);
  assert.deepEqual(writes, [
    [realHandle, env.__ksKeyIdObj.a, 4, 8],
    [realHandle, env.__ksKeyIdObj.b, 4, 6],
  ]);
});

test("materializeProxy ignores non-lazy values without running traps or getters", () => {
  const { env } = loadBridgePreamble();
  let traps = 0;
  const proxied = new Proxy(
    {},
    {
      get() {
        traps += 1;
        return undefined;
      },
      ownKeys() {
        traps += 1;
        return [];
      },
      getOwnPropertyDescriptor() {
        traps += 1;
        return undefined;
      },
    },
  );
  assert.equal(env.__ksMaterializeProxy(proxied), 0);
  let getters = 0;
  const plain = {};
  Object.defineProperty(plain, env.__ksLazyPeekSym, {
    configurable: true,
    get() {
      getters += 1;
      return { handle: 99 };
    },
  });
  assert.equal(env.__ksMaterializeProxy(plain), 0);
  assert.equal(env.__ksMaterializeProxy(null), 0);
  assert.equal(env.__ksMaterializeProxy(17), 0);
  env.__ksOurV8.set(plain, 83);
  assert.equal(env.__ksMaterializeProxy(plain), 83);
  assert.equal(traps, 0);
  assert.equal(getters, 0);
});

test("gopd top fast path invalidates on write, dirty lease and epoch bump", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 91;
  const shell = targetForHandle(env, handle);
  env.__ksAttachShellLease(shell, handle, undefined);
  const keyId = internKeyId(env, "prop");
  let gopdCalls = 0;
  state.fns.shimGopd = () => {
    gopdCalls += 1;
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return { value: 5, writable: true, enumerable: true, configurable: true };
  };
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 5);
  assert.equal(gopdCalls, 1);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 5);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 5);
  assert.equal(gopdCalls, 1);

  const setCalls = [];
  state.fns.shimSetId = (...args) => {
    setCalls.push(args);
    return 1;
  };
  assert.equal(env.__ksBridgeTrapSet(shell, "prop", 7, undefined), true);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.dirty[keyId], 7);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 7);
  assert.equal(gopdCalls, 1);
  assert.equal(setCalls.length, 0);

  env.__ks_boa_lease_flush_dirty();
  assert.equal(setCalls.length, 1);
  assert.equal(lease.dirty, null);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 7);
  assert.equal(gopdCalls, 1);

  const epoch = state.memory[LEASE_EPOCH_IDX];
  state.memory[LEASE_EPOCH_IDX] = (epoch + 1) >>> 0;
  state.fns.shimGopd = () => {
    gopdCalls += 1;
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return { value: 11, writable: true, enumerable: true, configurable: true };
  };
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 11);
  assert.equal(gopdCalls, 2);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "prop").value, 11);
  assert.equal(gopdCalls, 2);
});

test("shell self fast path serves owned leases and rejects inherited receivers", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 73;
  const shell = targetForHandle(env, handle);
  const proxy = new Proxy(shell, {
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
  });
  env.__ksOurV8.set(proxy, handle);
  internKeyId(env, "prop");
  let crossings = 0;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 4.5;
  };
  assert.equal(proxy.prop, 4.5);
  assert.equal(proxy.prop, 4.5);
  assert.equal(crossings, 1);
  assert.equal(shell[env.__ksShellSelf], proxy);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(Object.prototype.hasOwnProperty.call(lease, "ref"), false);
  assert.equal(proxy.prop, 4.5);
  assert.equal(crossings, 1);
  const child = Object.create(proxy);
  state.fns.shimGet = () => {
    crossings += 1;
    return 99;
  };
  assert.equal(child.prop, 99);
  assert.equal(crossings, 2);
  assert.equal(proxy.prop, 4.5);
  assert.equal(crossings, 2);
});

test("cached epoch view refreshes after detached wasm memory growth", () => {
  const { env, state } = loadBridgePreamble();
  const memory = new WebAssembly.Memory({ initial: 1 });
  const oldView = new Uint32Array(memory.buffer);
  state.memory = oldView;
  oldView[LEASE_EPOCH_IDX] = 3;
  const handle = 74;
  const shell = targetForHandle(env, handle);
  const recv = {};
  env.__ksOurV8.set(recv, handle);
  internKeyId(env, "prop");
  let crossings = 0;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 4.5;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 4.5);
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 4.5);
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 4.5);
  assert.equal(crossings, 1);
  memory.grow(1);
  assert.equal(oldView[LEASE_EPOCH_IDX], undefined);
  state.memory = new Uint32Array(memory.buffer);
  state.memory[LEASE_EPOCH_IDX] = 4;
  state.fns.shimGetId = () => {
    crossings += 1;
    setLeaseFlags(state, 1);
    return 7.5;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 7.5);
  assert.equal(crossings, 2);
  assert.equal(env.__ksBridgeTrapGet(shell, "prop", recv), 7.5);
  assert.equal(crossings, 2);
});

test("Object.prototype prototype leases avoid WeakRef and expire on epoch bump", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 75;
  const shell = targetForHandle(env, handle);
  const objectProto = Object.prototype;
  state.fns.shimGetProto = () => {
    setLeaseFlags(state, 128);
    return objectProto;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), objectProto);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), objectProto);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.protoIsObj, true);
  assert.equal(lease.proto, undefined);
  state.memory[LEASE_EPOCH_IDX] = (state.memory[LEASE_EPOCH_IDX] + 1) >>> 0;
  let calls = 0;
  const otherProto = { other: true };
  state.fns.shimGetProto = () => {
    calls += 1;
    setLeaseFlags(state, 128);
    return otherProto;
  };
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), otherProto);
  assert.equal(calls, 1);
  assert.equal(lease.protoIsObj, false);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), otherProto);
  assert.equal(calls, 1);
});

test("prototype lease top path serves Object.prototype, null and weakrefs and falls back", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 80;
  const shell = targetForHandle(env, handle);
  const lease = env.__ksLeaseEnsure(handle);
  assert.ok(lease);
  env.__ksAttachShellLease(shell, handle, undefined);
  lease.protoSet = true;
  lease.protoIsObj = true;
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), Object.prototype);
  assert.equal(state.calls.length, 0);

  lease.protoIsObj = false;
  lease.proto = null;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), null);
  assert.equal(state.calls.length, 0);

  const proto = { custom: true };
  lease.proto = new WeakRef(proto);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), proto);
  assert.equal(state.calls.length, 0);

  state.fns.shimGetProto = () => {
    setLeaseFlags(state, 128);
    return null;
  };
  state.memory[LEASE_EPOCH_IDX] = (state.memory[LEASE_EPOCH_IDX] + 1) >>> 0;
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), null);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
  assert.equal(env.__ksBridgeTrapGetPrototypeOf(shell), null);
  assert.equal(state.calls.filter((c) => c.name === "shimGetProto").length, 1);
  assert.equal(lease.protoSet, true);
  assert.equal(lease.proto, null);
});

test("v8 probe fn plan encodes plain method getter and setter once and caches ids", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  const planWords = state.planOffset >>> 2;
  const proto = {
    plain(x) {
      return this.base + x;
    },
  };
  const obj = Object.create(proto);
  obj.base = 10;
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "plain");
  assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), -1);
  const src = Function.prototype.toString.call(proto.plain);
  const flag = state.memory[HOST_META_IDX + 4];
  assert.equal(flag, src.length);
  assert.equal(
    new TextDecoder().decode(new Uint8Array(state.memory.buffer, state.stringOffset, flag)),
    src,
  );
  assert.equal(state.memory[planWords + 172], 7);
  state.memory[HOST_META_IDX + 4] = 0;
  new Uint8Array(state.memory.buffer, state.stringOffset, src.length).fill(0x21);
  assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);

  let stored = 4;
  const accProto = {};
  Object.defineProperty(accProto, "getterProp", {
    configurable: true,
    get() {
      return this.base + stored;
    },
  });
  Object.defineProperty(accProto, "setterProp", {
    configurable: true,
    set(v) {
      stored = v;
    },
  });
  const acc = Object.create(accProto);
  env.__ks_v8_mirror_set(1, acc);
  env.__ks_v8_key_set(2, "getterProp");
  env.__ks_v8_key_set(3, "setterProp");
  assert.equal(env.__ks_v8_probe_fn_plan(1, 2, 0), 0);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 2, 1), -2);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 2, 1), 2);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 3, 1), 0);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 3, 2), -3);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 3, 2), 3);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 2, 3), 0);

  const wideProto = {
    wide() {
      return "é";
    },
  };
  env.__ks_v8_mirror_set(2, Object.create(wideProto));
  env.__ks_v8_key_set(4, "wide");
  assert.equal(env.__ks_v8_probe_fn_plan(2, 4, 0), -4);
  const wideSrc = Function.prototype.toString.call(wideProto.wide);
  const wideFlag = state.memory[HOST_META_IDX + 4];
  assert.equal(wideFlag, 0x8000 | wideSrc.length);
  assert.deepEqual(
    Array.from(new Uint16Array(state.memory.buffer, state.stringOffset, wideSrc.length)),
    Array.from({ length: wideSrc.length }, (_, i) => wideSrc.charCodeAt(i)),
  );
});

test("v8 probe fn plan syncs String.prototype.slice freshness without invoking getters", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  const okWord = (state.planOffset >>> 2) + 172;
  const obj = { ping() { return 1; } };
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "ping");
  const origDesc = Object.getOwnPropertyDescriptor(String.prototype, "slice");
  let getterCalls = 0;
  try {
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), -1);
    assert.equal(state.memory[okWord], 7);
    String.prototype.slice = function slice() { return ""; };
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    assert.equal(state.memory[okWord], 6);
    Object.defineProperty(String.prototype, "slice", {
      configurable: true,
      get() {
        getterCalls += 1;
        throw new Error("slice getter");
      },
    });
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    assert.equal(state.memory[okWord], 6);
    assert.equal(getterCalls, 0);
    Object.defineProperty(String.prototype, "slice", origDesc);
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    assert.equal(state.memory[okWord], 7);
  } finally {
    Object.defineProperty(String.prototype, "slice", origDesc);
  }
});

test("v8 probe fn plan syncs Math.imul freshness without invoking getters", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  const okWord = (state.planOffset >>> 2) + 173;
  const obj = { ping() { return 1; } };
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "ping");
  const origMathDesc = Object.getOwnPropertyDescriptor(globalThis, "Math");
  const origImulDesc = Object.getOwnPropertyDescriptor(Math, "imul");
  let getterCalls = 0;
  try {
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), -1);
    assert.equal(state.memory[okWord], 1);
    Math.imul = function imul() { return 0; };
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    Object.defineProperty(Math, "imul", origImulDesc);
    assert.equal(state.memory[okWord], 0);
    Object.defineProperty(Math, "imul", {
      configurable: true,
      get() {
        getterCalls += 1;
        throw new Error("imul getter");
      },
    });
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    Object.defineProperty(Math, "imul", origImulDesc);
    assert.equal(state.memory[okWord], 0);
    assert.equal(getterCalls, 0);
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    assert.equal(state.memory[okWord], 1);
    Object.defineProperty(globalThis, "Math", {
      configurable: true,
      get() {
        getterCalls += 1;
        throw new Error("Math getter");
      },
    });
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    Object.defineProperty(globalThis, "Math", origMathDesc);
    assert.equal(state.memory[okWord], 0);
    assert.equal(getterCalls, 0);
    globalThis.Math = {};
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    Object.defineProperty(globalThis, "Math", origMathDesc);
    assert.equal(state.memory[okWord], 0);
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 1);
    assert.equal(state.memory[okWord], 1);
  } finally {
    Object.defineProperty(globalThis, "Math", origMathDesc);
    Object.defineProperty(Math, "imul", origImulDesc);
  }
});

test("v8 probe fn plan rejects proxies, proxy prototypes, async, generators and getters", () => {
  const originalDesc = Object.getOwnPropertyDescriptor(globalThis, "Proxy");
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    keepProxy: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  let traps = 0;
  try {
    const real = { method() { return 1; } };
    const proxy = new Proxy(real, {
      get(t, k, r) {
        traps += 1;
        return Reflect.get(t, k, r);
      },
      getOwnPropertyDescriptor(t, k) {
        traps += 1;
        return Reflect.getOwnPropertyDescriptor(t, k);
      },
      getPrototypeOf(t) {
        traps += 1;
        return Reflect.getPrototypeOf(t);
      },
    });
    env.__ks_v8_mirror_set(0, proxy);
    env.__ks_v8_key_set(1, "method");
    assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 0), 0);
    assert.equal(traps, 0);

    const child = Object.create(proxy);
    env.__ks_v8_mirror_set(1, child);
    assert.equal(env.__ks_v8_probe_fn_plan(1, 1, 0), 0);
    assert.equal(traps, 0);

    const proxyFn = new Proxy(function target() { return 1; }, {
      getPrototypeOf(t) {
        traps += 1;
        return Reflect.getPrototypeOf(t);
      },
    });
    const holder = { proxyFn };
    env.__ks_v8_mirror_set(2, holder);
    env.__ks_v8_key_set(2, "proxyFn");
    assert.equal(env.__ks_v8_probe_fn_plan(2, 2, 0), 0);
    assert.equal(traps, 0);

    const asyncHolder = { run: async function run() { return 1; } };
    env.__ks_v8_mirror_set(3, asyncHolder);
    env.__ks_v8_key_set(3, "run");
    assert.equal(env.__ks_v8_probe_fn_plan(3, 3, 0), 0);

    const genHolder = { steps: function* steps() { yield 1; } };
    env.__ks_v8_mirror_set(4, genHolder);
    env.__ks_v8_key_set(4, "steps");
    assert.equal(env.__ks_v8_probe_fn_plan(4, 4, 0), 0);

    let getterCalls = 0;
    const getterHolder = {};
    Object.defineProperty(getterHolder, "backed", {
      configurable: true,
      get() {
        getterCalls += 1;
        return function backed() { return 2; };
      },
    });
    env.__ks_v8_mirror_set(5, getterHolder);
    env.__ks_v8_key_set(5, "backed");
    assert.equal(env.__ks_v8_probe_fn_plan(5, 5, 0), 0);
    assert.equal(getterCalls, 0);

    const dataHolder = { data: function data() { return 3; } };
    env.__ks_v8_mirror_set(6, dataHolder);
    env.__ks_v8_key_set(6, "data");
    assert.equal(env.__ks_v8_probe_fn_plan(6, 6, 1), 0);
    assert.equal(env.__ks_v8_probe_fn_plan(6, 6, 2), 0);
  } finally {
    if (originalDesc) Reflect.defineProperty(globalThis, "Proxy", originalDesc);
  }
});

function writeRevalidateBuf(
  state,
  binds,
  props,
  needSlice = false,
  needMathImul = false,
  needStringCtor = false,
  needBrand = false,
  brandKeyId = 0,
) {
  const base = state.planOffset >>> 2;
  const mem = state.memory;
  for (let i = 0; i < 48; i++) mem[base + i] = 0;
  mem[base] =
    (binds.length |
      (needSlice ? 0x100 : 0) |
      (needMathImul ? 0x200 : 0) |
      (needStringCtor ? 0x400 : 0) |
      (needBrand ? 0x800 : 0)) >>>
    0;
  mem[base + 1] = props.length;
  for (let i = 0; i < binds.length; i++) {
    const b = base + 2 + i * 3;
    mem[b] = binds[i][0] >>> 0;
    mem[b + 1] = binds[i][1] >>> 0;
    mem[b + 2] = binds[i][2] >>> 0;
  }
  for (let j = 0; j < props.length; j++) mem[base + 26 + j] = props[j] >>> 0;
  mem[base + 46] = brandKeyId >>> 0;
  return base;
}

test("v8 revalidate slot validates methods/getters/setters and packs primitive own data props", () => {
  const { env, state } = loadPlanEnv();
  const fnStep = function step(a) { return a; };
  const fnGet = function getNext() { return 1; };
  const fnSet = function setNext(v) {};
  const fnInc = function inc() {};
  const fnCombine = function combine() {};
  env.__ksV8FnPlanId.set(fnStep, 3);
  env.__ksV8FnPlanId.set(fnGet, 4);
  env.__ksV8FnPlanId.set(fnSet, 5);
  env.__ksV8FnPlanId.set(fnInc, 6);
  env.__ksV8FnPlanId.set(fnCombine, 7);
  const proto = {};
  Object.defineProperty(proto, "next", {
    configurable: true,
    enumerable: false,
    get: fnGet,
    set: fnSet,
  });
  const obj = Object.create(proto);
  obj.step = fnStep;
  obj.inc = fnInc;
  obj.combine = fnCombine;
  obj.count = 42;
  obj.flag = true;
  env.__ks_v8_mirror_set(7, obj);
  env.__ks_v8_key_set(1, "step");
  env.__ks_v8_key_set(2, "next");
  env.__ks_v8_key_set(3, "inc");
  env.__ks_v8_key_set(4, "combine");
  env.__ks_v8_key_set(5, "count");
  env.__ks_v8_key_set(6, "flag");
  const base = writeRevalidateBuf(
    state,
    [
      [1, 0, 3],
      [2, 1, 4],
      [2, 2, 5],
      [4, 0, 7],
    ],
    [5, 6],
    true,
  );
  assert.equal(env.__ks_v8_revalidate_slot(7), (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 8) | (1 << 9));
  assert.equal(state.memory[base + 172], 1);
  assert.equal(state.memory[base + 30], (7 << 8) | 4);
  const f64 = new Float64Array(1);
  const u32 = new Uint32Array(f64.buffer);
  f64[0] = 42;
  assert.equal(state.memory[base + 31], u32[0]);
  assert.equal(state.memory[base + 32], u32[1]);
  assert.equal(state.memory[base + 34], (7 << 8) | 3);
  assert.equal(state.memory[base + 35], 0);
  assert.equal(state.memory[base + 36], 0);

  obj.step = function replacement() {};
  Object.defineProperty(proto, "next", { configurable: true, get: fnGet, set: undefined });
  obj.combine = 123;
  assert.equal(
    env.__ks_v8_revalidate_slot(7),
    (1 << 1) | (1 << 8) | (1 << 9),
  );
  Object.defineProperty(proto, "next", {
    configurable: true,
    writable: true,
    value: 5,
  });
  assert.equal(
    env.__ks_v8_revalidate_slot(7),
    (1 << 8) | (1 << 9),
  );
  const origSliceDesc = Object.getOwnPropertyDescriptor(String.prototype, "slice");
  try {
    String.prototype.slice = function slice() { return ""; };
    env.__ks_v8_revalidate_slot(7);
    assert.equal(state.memory[base + 172], 0);
  } finally {
    Object.defineProperty(String.prototype, "slice", origSliceDesc);
  }
});

test("v8 revalidate slot rejects proxies and proxy prototypes without traps", () => {
  const { env, state } = loadPlanEnv();
  const fn = function method() {};
  env.__ksV8FnPlanId.set(fn, 9);
  env.__ks_v8_key_set(1, "method");
  env.__ks_v8_key_set(2, "other");
  let traps = 0;
  const handler = {
    get(t, k, r) {
      traps += 1;
      return Reflect.get(t, k, r);
    },
    getOwnPropertyDescriptor(t, k) {
      traps += 1;
      return Reflect.getOwnPropertyDescriptor(t, k);
    },
    getPrototypeOf(t) {
      traps += 1;
      return Reflect.getPrototypeOf(t);
    },
  };
  const proxy = new env.__ksProxyWrapper({ method: fn }, handler);
  env.__ks_v8_mirror_set(8, proxy);
  writeRevalidateBuf(state, [[1, 0, 9], [1, 0, 9]], []);
  assert.equal(env.__ks_v8_revalidate_slot(8), 0);
  assert.equal(traps, 0);
  const child = Object.create(proxy);
  child.other = fn;
  env.__ks_v8_mirror_set(9, child);
  writeRevalidateBuf(state, [[2, 0, 9], [2, 0, 9]], []);
  assert.equal(env.__ks_v8_revalidate_slot(9), 0);
  assert.equal(traps, 0);
});

test("v8 revalidate slot skips accessor, inherited and non-primitive props without getters", () => {
  const { env, state } = loadPlanEnv();
  let getterCalls = 0;
  const proto = { inherited: 7 };
  const obj = Object.create(proto);
  const method = function method() {};
  env.__ksV8FnPlanId.set(method, 2);
  obj.first = method;
  obj.second = method;
  Object.defineProperty(obj, "acc", {
    configurable: true,
    enumerable: true,
    get() {
      getterCalls += 1;
      return 5;
    },
  });
  obj.objVal = { x: 1 };
  obj.num = 42;
  env.__ks_v8_mirror_set(10, obj);
  env.__ks_v8_key_set(1, "acc");
  env.__ks_v8_key_set(2, "inherited");
  env.__ks_v8_key_set(3, "objVal");
  env.__ks_v8_key_set(4, "first");
  env.__ks_v8_key_set(5, "second");
  env.__ks_v8_key_set(6, "num");
  const base = writeRevalidateBuf(state, [[4, 0, 2], [5, 0, 2]], [1, 2]);
  assert.equal(env.__ks_v8_revalidate_slot(10), 0b11);
  assert.equal(getterCalls, 0);
  assert.equal(state.memory[base + 30], 0);
  assert.equal(state.memory[base + 34], 0);
  const badBase = writeRevalidateBuf(state, [[4, 0, 2], [5, 0, 2]], [2, 3]);
  assert.equal(env.__ks_v8_revalidate_slot(10), 0b11);
  assert.equal(getterCalls, 0);
  assert.equal(state.memory[badBase + 30], 0);
  assert.equal(state.memory[badBase + 34], 0);
  const goodBase = writeRevalidateBuf(state, [[4, 0, 2], [5, 0, 2]], [2, 6]);
  assert.equal(env.__ks_v8_revalidate_slot(10), (1 << 0) | (1 << 1) | (1 << 9));
  assert.equal(getterCalls, 0);
  assert.equal(state.memory[goodBase + 30], 0);
  assert.equal(state.memory[goodBase + 34] & 0xff, 4);

  // Interned strings pack tag 5 and cached leaseable objects pack tag 6.
  const [, , boaCache] = env.__ks_bridge_maps();
  const children = [1, 2];
  obj.tag = "DIV";
  obj.children = children;
  env.__ks_v8_str_set(7, "DIV");
  env.__ks_v8_mirror_set(11, obj.objVal);
  boaCache.set(obj.objVal, 0x1_0000_002a);
  env.__ks_v8_mirror_set(12, children);
  boaCache.set(children, 99);
  env.__ks_v8_key_set(7, "tag");
  env.__ks_v8_key_set(8, "children");
  const packBase = writeRevalidateBuf(state, [[4, 0, 2], [5, 0, 2]], [7, 3, 8]);
  assert.equal(env.__ks_v8_revalidate_slot(10), 0b11 | (1 << 8) | (1 << 9) | (1 << 10));
  assert.equal(state.memory[packBase + 30] & 0xff, 5);
  assert.equal(state.memory[packBase + 31], 7);
  assert.equal(state.memory[packBase + 34] & 0xff, 6);
  assert.equal(state.memory[packBase + 35], 0x2a);
  assert.equal(state.memory[packBase + 36], 1);
  assert.equal(state.memory[packBase + 37], 11);
  assert.equal(state.memory[packBase + 38] & 0xff, 6);
  assert.equal(state.memory[packBase + 39], 99);
  assert.equal(state.memory[packBase + 40], 0);
  assert.equal(state.memory[packBase + 41], 12);
});

function writeDirtyBatch(state, entries) {
  const base = state.planOffset >>> 2;
  const mem = state.memory;
  const f64 = new Float64Array(1);
  const u32 = new Uint32Array(f64.buffer);
  for (let i = 0; i < entries.length; i++) {
    const e = entries[i];
    const off = base + i * 5;
    mem[off] = e.slot >>> 0;
    mem[off + 1] = e.key >>> 0;
    mem[off + 2] = e.tag >>> 0;
    if (e.tag === 4) {
      f64[0] = e.value;
      mem[off + 3] = u32[0];
      mem[off + 4] = u32[1];
    } else {
      mem[off + 3] = (e.lo ?? 0) >>> 0;
      mem[off + 4] = (e.hi ?? 0) >>> 0;
    }
  }
  return base;
}

test("direct get flush writes dirty scalars before the read and discards a dirty throw", () => {
  const { env, state } = loadPlanEnv();
  const object = {};
  Object.defineProperty(object, "sum", {
    configurable: true,
    get() {
      return this.x * 2;
    },
  });
  env.__ks_v8_mirror_set(1, object);
  env.__ks_v8_key_set(1, "x");
  env.__ks_v8_key_set(2, "sum");
  writeDirtyBatch(state, [{ slot: 1, key: 1, tag: 4, value: 21 }]);
  assert.equal(env.__ks_v8_get_id_direct_flush(1, 2, 1), 42);
  assert.equal(object.x, 21);
  assert.equal(env.__ks_host_take_val(), undefined);

  const boom = new Error("dirty set");
  const thrower = {};
  const target = {};
  const resultObj = { fresh: true };
  env.__ks_v8_mirror_set(2, thrower);
  env.__ks_v8_mirror_set(3, target);
  env.__ks_v8_key_set(3, "bad");
  env.__ks_v8_key_set(4, "ok");
  env.__ks_v8_key_set(5, "value");
  let setCalls = 0;
  Object.defineProperty(thrower, "bad", {
    configurable: true,
    set() {
      setCalls += 1;
      throw boom;
    },
  });
  target.ok = 5;
  Object.defineProperty(target, "value", {
    configurable: true,
    get() {
      return resultObj;
    },
  });
  writeDirtyBatch(state, [{ slot: 2, key: 3, tag: 4, value: 3 }]);
  assert.equal(env.__ks_v8_get_id_direct_flush(3, 4, 1), 5);
  assert.equal(setCalls, 1);
  assert.equal(env.__ks_host_take_val(), undefined);
  writeDirtyBatch(state, [{ slot: 2, key: 3, tag: 4, value: 4 }]);
  assert.ok(Number.isNaN(env.__ks_v8_get_id_direct_flush(3, 5, 1)));
  assert.equal(setCalls, 2);
  assert.equal(env.__ks_host_take_val(), resultObj);
});

test("v8 dirty batch flushes scalars and reports write failures and throws", () => {
  const { env, state } = loadPlanEnv();
  const a = {};
  const b = {};
  const c = {};
  env.__ks_v8_mirror_set(1, a);
  env.__ks_v8_mirror_set(2, b);
  env.__ks_v8_mirror_set(3, c);
  env.__ks_v8_key_set(1, "num");
  env.__ks_v8_key_set(2, "flag");
  env.__ks_v8_key_set(3, "nil");
  env.__ks_v8_key_set(4, "undef");
  env.__ks_v8_key_set(5, "str");
  env.__ks_v8_str_set(7, "cached value");
  writeDirtyBatch(state, [
    { slot: 1, key: 1, tag: 4, value: 42.5 },
    { slot: 2, key: 2, tag: 3 },
    { slot: 2, key: 3, tag: 1 },
    { slot: 3, key: 4, tag: 0 },
    { slot: 1, key: 5, tag: 5, lo: 7 },
  ]);
  assert.equal(env.__ks_v8_flush_dirty_batch(5), 1);
  assert.equal(a.num, 42.5);
  assert.equal(a.str, "cached value");
  assert.equal(b.flag, true);
  assert.equal(b.nil, null);
  assert.equal("undef" in c, true);
  assert.equal(c.undef, undefined);
  assert.equal(env.__ks_v8_flush_dirty_batch(0), 1);

  const ro = {};
  env.__ks_v8_mirror_set(4, ro);
  env.__ks_v8_key_set(6, "ro");
  Object.defineProperty(ro, "ro", { value: 1, writable: false, configurable: true });
  writeDirtyBatch(state, [{ slot: 4, key: 6, tag: 4, value: 9 }]);
  assert.equal(env.__ks_v8_flush_dirty_batch(1), 0);
  assert.equal(ro.ro, 1);

  const boom = new Error("dirty set");
  const thrower = {};
  env.__ks_v8_mirror_set(5, thrower);
  env.__ks_v8_key_set(7, "bad");
  Object.defineProperty(thrower, "bad", {
    configurable: true,
    set() {
      throw boom;
    },
  });
  writeDirtyBatch(state, [{ slot: 5, key: 7, tag: 4, value: 3 }]);
  assert.equal(env.__ks_v8_flush_dirty_batch(1), 2);
  assert.equal(env.__ks_host_take_val(), boom);
});

test("v8 dirty batch decodes Boa strings across more than 8 entries", () => {
  let planState;
  const { env, state } = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => planState.planOffset },
  });
  planState = state;
  env.__ks_bridge_tramp_shims();
  const target = {};
  env.__ks_v8_mirror_set(1, target);
  const entries = [];
  const expected = [];
  let offset = 2048;
  for (let i = 0; i < 14; i++) {
    const key = "p" + i;
    env.__ks_v8_key_set(i + 1, key);
    let text;
    let flag;
    let utf16 = false;
    if (i === 0) {
      text = "a\0Z~";
      flag = text.length;
    } else if (i === 1) {
      text = "héllo😀";
      flag = 0x10000 | text.length;
      utf16 = true;
    } else if (i === 2) {
      text = "\ud800x";
      flag = 0x8000 | text.length;
      utf16 = true;
    } else {
      text = "v" + i;
      flag = text.length;
    }
    const ptr = state.stringOffset + offset;
    if (utf16) {
      const units = new Uint16Array(state.memory.buffer, ptr, text.length);
      for (let j = 0; j < text.length; j++) units[j] = text.charCodeAt(j);
      offset += (text.length * 2 + 3) & ~3;
    } else {
      const bytes = new Uint8Array(state.memory.buffer, ptr, text.length);
      for (let j = 0; j < text.length; j++) bytes[j] = text.charCodeAt(j);
      offset += (text.length + 3) & ~3;
    }
    entries.push({ slot: 1, key: i + 1, tag: 8, lo: ptr - state.stringOffset, hi: flag });
    expected.push([key, text]);
  }
  writeDirtyBatch(state, entries);
  assert.equal(env.__ks_v8_flush_dirty_batch(14), 1);
  for (const [key, text] of expected) assert.equal(target[key], text);
  assert.equal(env.__ks_v8_flush_dirty_batch(25), 0);
});

test("v8 revalidate slot gates slice check and dedupes shared-key descriptors", () => {
  const origGopd = Reflect.getOwnPropertyDescriptor;
  let nextReads = 0;
  Reflect.getOwnPropertyDescriptor = function (obj, key) {
    if (key === "next") nextReads += 1;
    return origGopd(obj, key);
  };
  let env;
  let state;
  try {
    ({ env, state } = loadPlanEnv());
  } finally {
    Reflect.getOwnPropertyDescriptor = origGopd;
  }
  let getCalls = 0;
  let setCalls = 0;
  const fnGet = function getNext() {
    getCalls += 1;
    return 1;
  };
  const fnSet = function setNext(v) {
    setCalls += 1;
  };
  env.__ksV8FnPlanId.set(fnGet, 4);
  env.__ksV8FnPlanId.set(fnSet, 5);
  const obj = {};
  Object.defineProperty(obj, "next", {
    configurable: true,
    enumerable: true,
    get: fnGet,
    set: fnSet,
  });
  env.__ks_v8_mirror_set(7, obj);
  env.__ks_v8_key_set(1, "next");
  const okWord = (state.planOffset >>> 2) + 172;

  writeRevalidateBuf(state, [[1, 1, 4], [1, 2, 5]], [], false);
  state.memory[okWord] = 7;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[okWord], 7);
  assert.equal(nextReads, 1);

  writeRevalidateBuf(state, [[1, 1, 4], [1, 2, 5]], [], true);
  state.memory[okWord] = 7;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[okWord], 7);
  assert.equal(nextReads, 2);
  assert.equal(getCalls, 0);
  assert.equal(setCalls, 0);

  const origSlice = Object.getOwnPropertyDescriptor(String.prototype, "slice");
  try {
    String.prototype.slice = function slice() { return ""; };
    state.memory[okWord] = 7;
    assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
    assert.equal(state.memory[okWord], 6);
    assert.equal(nextReads, 3);
    assert.equal(getCalls, 0);
    assert.equal(setCalls, 0);
  } finally {
    Object.defineProperty(String.prototype, "slice", origSlice);
  }
});

test("v8 revalidate slot gates Math.imul check on bind flag bit", () => {
  const { env, state } = loadPlanEnv();
  const fn = function method() {};
  env.__ksV8FnPlanId.set(fn, 1);
  const obj = { method: fn };
  env.__ks_v8_mirror_set(7, obj);
  env.__ks_v8_key_set(1, "method");
  const okWord = (state.planOffset >>> 2) + 173;
  writeRevalidateBuf(state, [[1, 0, 1], [1, 0, 1]], [], false, false);
  state.memory[okWord] = 7;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[okWord], 7);
  writeRevalidateBuf(state, [[1, 0, 1], [1, 0, 1]], [], false, true);
  state.memory[okWord] = 7;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[okWord], 1);
  const savedImul = Math.imul;
  try {
    Math.imul = function fake() { return 0; };
    state.memory[okWord] = 7;
    assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
    assert.equal(state.memory[okWord], 0);
  } finally {
    Math.imul = savedImul;
  }
  writeRevalidateBuf(state, [[1, 0, 1], [1, 0, 1]], [], true, true);
  state.memory[okWord] = 7;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[okWord], 1);
});

test("v8 proto brand check accepts branded ES6 classes and rejects tampering", () => {
  const { env } = loadBridgePreamble();
  class MockElement {
    _brand() {
      if (!(this instanceof MockElement)) throw new TypeError("Illegal invocation");
    }
    get tagName() {
      this._brand();
      return "DIV";
    }
  }
  const proto = MockElement.prototype;
  assert.equal(env.__ksCheckProtoBrand(new MockElement(), proto, "_brand"), 1);

  const shadowed = new MockElement();
  shadowed._brand = function _brand() {};
  assert.equal(env.__ksCheckProtoBrand(shadowed, proto, "_brand"), 0);

  class Sub extends MockElement {}
  assert.equal(env.__ksCheckProtoBrand(new Sub(), proto, "_brand"), 0);

  const origTypeError = Object.getOwnPropertyDescriptor(globalThis, "TypeError");
  try {
    Object.defineProperty(globalThis, "TypeError", {
      configurable: true,
      writable: true,
      value: function FakeTypeError() {},
    });
    assert.equal(env.__ksCheckProtoBrand(new MockElement(), proto, "_brand"), 0);
  } finally {
    Object.defineProperty(globalThis, "TypeError", origTypeError);
  }

  Object.defineProperty(MockElement, Symbol.hasInstance, {
    configurable: true,
    value: () => false,
  });
  assert.equal(env.__ksCheckProtoBrand(new MockElement(), proto, "_brand"), 0);
  delete MockElement[Symbol.hasInstance];
  assert.equal(env.__ksCheckProtoBrand(new MockElement(), proto, "_brand"), 1);

  function Legacy() {}
  const legacyProto = {
    _brand() {
      if (!(this instanceof Legacy)) throw new TypeError("Illegal invocation");
    },
  };
  Object.defineProperty(legacyProto, "constructor", {
    value: Legacy,
    writable: true,
    enumerable: false,
    configurable: true,
  });
  Legacy.prototype = legacyProto;
  const legacy = Object.create(legacyProto);
  assert.equal(env.__ksCheckProtoBrand(legacy, legacyProto, "_brand"), 0);
  Object.defineProperty(Legacy, "prototype", { writable: false });
  assert.equal(env.__ksCheckProtoBrand(legacy, legacyProto, "_brand"), 0);

  class WrongBrandName {
    _brand() {
      if (!(this instanceof OtherName)) throw new TypeError("Illegal invocation");
    }
  }
  assert.equal(
    env.__ksCheckProtoBrand(new WrongBrandName(), WrongBrandName.prototype, "_brand"),
    0,
  );
});

test("v8 probe fn plan enforces brand checks per receiver", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  class MockElement {
    _brand() {
      if (!(this instanceof MockElement)) throw new TypeError("Illegal invocation");
    }
    get tagName() {
      this._brand();
      return "DIV";
    }
  }
  const obj = new MockElement();
  env.__ks_v8_mirror_set(0, obj);
  env.__ks_v8_key_set(1, "tagName");
  const okWord = (state.planOffset >>> 2) + 172;
  assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 1), -1);
  assert.equal((state.memory[okWord] & 8) !== 0, true);
  state.memory[HOST_META_IDX + 4] = 0;
  assert.equal(env.__ks_v8_probe_fn_plan(0, 1, 1) > 0, true);
  assert.equal((state.memory[okWord] & 8) !== 0, true);

  const bad = new MockElement();
  Object.defineProperty(bad, "_brand", { value() {} });
  env.__ks_v8_mirror_set(1, bad);
  assert.equal(env.__ks_v8_probe_fn_plan(1, 1, 1), 0);
  assert.equal((state.memory[okWord] & 8) !== 0, false);
});

test("v8 revalidate slot checks brand key and refreshes intrinsic bits", () => {
  let state;
  const loaded = loadBridgePreamble({
    ascii: true,
    rawWasm: { ks_bridge_plan_buf_ptr: () => state.planOffset },
  });
  state = loaded.state;
  const { env } = loaded;
  env.__ks_bridge_proxy_traps();
  class MockElement {
    _brand() {
      if (!(this instanceof MockElement)) throw new TypeError("Illegal invocation");
    }
    tagName() {
      this._brand();
      return "DIV";
    }
  }
  const fn = MockElement.prototype.tagName;
  env.__ksV8FnPlanId.set(fn, 3);
  env.__ks_v8_mirror_set(7, new MockElement());
  env.__ks_v8_key_set(1, "tagName");
  env.__ks_v8_key_set(2, "_brand");
  const base = writeRevalidateBuf(
    state,
    [
      [1, 0, 3],
      [1, 0, 3],
    ],
    [],
    false,
    false,
    true,
    true,
    2,
  );
  state.memory[base + 172] = 0;
  assert.equal(env.__ks_v8_revalidate_slot(7), 0b11);
  assert.equal(state.memory[base + 172] & 2, 2);
  assert.equal(state.memory[base + 172] & 8, 8);

  const shadowed = new MockElement();
  Object.defineProperty(shadowed, "_brand", { value() {} });
  env.__ks_v8_mirror_set(8, shadowed);
  writeRevalidateBuf(
    state,
    [
      [1, 0, 3],
      [1, 0, 3],
    ],
    [],
    false,
    false,
    true,
    true,
    2,
  );
  state.memory[base + 172] = 0;
  assert.equal(env.__ks_v8_revalidate_slot(8), 0);
  assert.equal(state.memory[base + 172] & 8, 0);
});

test("null-prototype mirror, key and string tables ignore numeric prototype setters", () => {
  const { env } = loadBridgePreamble();
  const value = { slot: true };
  let intercepted = 0;
  const savedArray = Object.getOwnPropertyDescriptor(Array.prototype, "5");
  const savedObject = Object.getOwnPropertyDescriptor(Object.prototype, "5");
  try {
    Object.defineProperty(Array.prototype, "5", {
      configurable: true,
      set() {
        intercepted += 1;
      },
    });
    Object.defineProperty(Object.prototype, "5", {
      configurable: true,
      set() {
        intercepted += 1;
      },
    });
    env.__ks_v8_mirror_set(5, value);
    env.__ks_v8_key_set(5, "k");
    env.__ks_v8_str_set(5, "s");
  } finally {
    if (savedArray) Object.defineProperty(Array.prototype, "5", savedArray);
    else delete Array.prototype["5"];
    if (savedObject) Object.defineProperty(Object.prototype, "5", savedObject);
    else delete Object.prototype["5"];
  }
  assert.equal(intercepted, 0);
  assert.equal(env.__ksV8Mirror[5], value);
  assert.equal(env.__ksBoaKeys[5], "k");
  assert.equal(env.__ksIdToStr[5], "s");
  assert.equal(Object.getPrototypeOf(env.__ksV8Mirror), null);
  assert.equal(Object.getPrototypeOf(env.__ksBoaKeys), null);
  assert.equal(Object.getPrototypeOf(env.__ksIdToStr), null);
  env.__ks_v8_mirror_clear();
  assert.equal(env.__ksV8Mirror.length, 0);
  assert.equal(env.__ksV8Mirror[5], undefined);
});

test("lease key caches track writes and stay isolated from user descriptors", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 51;
  const shell = targetForHandle(env, handle);
  const proxy = new Proxy(shell, {
    get: env.__ksBridgeTrapGet,
    set: env.__ksBridgeTrapSet,
    getOwnPropertyDescriptor: env.__ksBridgeTrapGetOwnPropertyDescriptor,
  });
  env.__ksOurV8.set(proxy, handle);
  const keyId = internKeyId(env, "x");
  let reads = 0;
  state.fns.shimGetId = () => {
    reads += 1;
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 4;
  };
  assert.equal(proxy.x, 4);
  assert.equal(proxy.x, 4);
  assert.equal(proxy.x, 4);
  assert.equal(reads, 1);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.valsByKey.x, 4);
  assert.equal(lease.flags[keyId], 1 | 4 | 8 | 16 | 32);

  const first = Object.getOwnPropertyDescriptor(proxy, "x");
  assert.equal(first.value, 4);
  assert.equal(lease.descsByKey.x.value, 4);
  first.value = 999;
  first.writable = false;
  const second = Object.getOwnPropertyDescriptor(proxy, "x");
  assert.equal(second.value, 4);
  assert.equal(second.writable, true);
  assert.equal(lease.descsByKey.x.value, 4);

  proxy.x = 99;
  assert.equal(proxy.x, 99);
  assert.equal(lease.valsByKey.x, 99);
  assert.equal(lease.descsByKey, null);
  assert.equal(Object.getOwnPropertyDescriptor(proxy, "x").value, 99);

  proxy.x = undefined;
  assert.equal(proxy.x, undefined);
  assert.equal(lease.valsByKey, null);
  assert.equal(Object.getOwnPropertyDescriptor(proxy, "x").value, undefined);

  proxy.x = 7;
  assert.equal(proxy.x, 7);
  assert.equal(Object.getOwnPropertyDescriptor(proxy, "x").value, 7);
});

test("small plan writes invalidate lease key caches for reads and descriptors", () => {
  const { env, state } = loadPlanEnv();
  const envHandle = 3 * U32 + 5;
  const shell = targetForHandle(env, envHandle);
  const recv = {};
  env.__ksOurV8.set(recv, envHandle);
  env.__ks_v8_key_set(7, "count");
  const countKey = internKeyId(env, "count");
  let reads = 0;
  state.fns.shimGetId = () => {
    reads += 1;
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 7;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "count", recv), 7);
  assert.equal(env.__ksBridgeTrapGet(shell, "count", recv), 7);
  assert.equal(env.__ksBridgeTrapGet(shell, "count", recv), 7);
  assert.equal(reads, 1);
  const lease = env.__ksBoaLease.get(envHandle);
  assert.equal(lease.valsByKey.count, 7);
  const descriptor = env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "count");
  assert.equal(descriptor.value, 7);
  assert.equal(lease.descsByKey.count, descriptor);

  const epoch = state.memory[LEASE_EPOCH_IDX];
  writeSmallPlan(state, {
    flags: 4 | 16 | 2,
    regCount: 2,
    props: [7],
    envHandle,
    steps: [
      [0, 0, 0, 0],
      [5, 1, 0, 0],
      [9, 1, 0, 0],
      [37, 0, 255, 0],
    ],
  });
  const plan = env.__ksDecodeSmallPlan(epoch);
  assert.ok(plan);
  assert.equal(
    env.__ksRunSmallPlan(plan, 0, 9, undefined, undefined, undefined, undefined, 1, epoch),
    undefined,
  );
  assert.equal(lease.vals[countKey], 9);
  assert.equal(lease.valsByKey, null);
  assert.equal(lease.descsByKey, null);
  assert.equal(env.__ksBridgeTrapGet(shell, "count", recv), 9);
  assert.equal(env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "count").value, 9);
});

test("handle unwrap key always returns the handle and never enters key caches", () => {
  const { env, state } = loadBridgePreamble();
  const handle = 61;
  const shell = targetForHandle(env, handle);
  const recv = {};
  env.__ksOurV8.set(recv, handle);
  const magic = "__ks_boa_handle_unwrap_7f2a__";
  internKeyId(env, "value");
  state.fns.shimGetId = () => {
    setLeaseFlags(state, 1 | 2 | 4 | 8 | 16);
    return 5;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "value", recv), 5);
  assert.equal(env.__ksBridgeTrapGet(shell, "value", recv), 5);
  assert.equal(env.__ksBridgeTrapGet(shell, "value", recv), 5);
  const lease = env.__ksBoaLease.get(handle);
  assert.equal(lease.valsByKey.value, 5);
  assert.equal(Object.prototype.hasOwnProperty.call(lease.valsByKey, magic), false);
  env.__ksBridgeTrapGetOwnPropertyDescriptor(shell, "value");
  assert.equal(Object.prototype.hasOwnProperty.call(lease.descsByKey, magic), false);

  const magicKeyId = internKeyId(env, magic);
  lease.flags[magicKeyId] = 1 | 4 | 8 | 16 | 32;
  lease.vals[magicKeyId] = "shadow";
  assert.equal(env.__ksBridgeTrapGet(shell, magic, recv), handle);
  assert.equal(env.__ksBridgeTrapGet(shell, magic, undefined), handle);
  assert.equal(lease.valsByKey[magic], undefined);
});

test("__ks_v8_ta_subarray pristine views pin, pack elements and mark ran=0", () => {
  const { env, state } = loadBridgePreamble();
  assert.equal(state.proxyTrackingActive, true);
  const bytes = new Uint8Array([10, 20, 30, 40, 50, 60, 70, 80]);
  env.__ks_v8_mirror_set(3, bytes);
  const preSlot = 9;
  const preWeak = 2 * U32 + 11;
  const view = env.__ks_v8_ta_subarray(3, 2, 6, 1, preSlot, preWeak);
  assert.ok(view instanceof Uint8Array);
  assert.deepEqual([...view], [30, 40, 50, 60]);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[HOST_META_IDX + 9], 1);
  assert.equal(env.__ksV8Mirror[preSlot], view);
  assert.equal(env.__ksV8MirrorSlots.get(view), preSlot);
  assert.equal(env.__ksV8BoaCache.get(view), preWeak);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 3 | (4 << 8));
  assert.notEqual(state.memory[HOST_META_IDX + 7], 0);
  assert.deepEqual(
    [...new Float64Array(state.memory.buffer, state.scratchOffset, 4)],
    [30, 40, 50, 60],
  );

  const noEnd = env.__ks_v8_ta_subarray(3, 5, 0, 0, 10, 2 * U32 + 12);
  assert.deepEqual([...noEnd], [60, 70, 80]);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 3 | (3 << 8));
  assert.deepEqual(
    [...new Float64Array(state.memory.buffer, state.scratchOffset, 3)],
    [60, 70, 80],
  );

  const f32 = new Float32Array([1.5, -2.25, 3.5]);
  env.__ks_v8_mirror_set(4, f32);
  const f32View = env.__ks_v8_ta_subarray(4, 1, 3, 1, 11, 2 * U32 + 13);
  assert.ok(f32View instanceof Float32Array);
  assert.deepEqual([...f32View], [-2.25, 3.5]);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 1 | (2 << 8));
  assert.deepEqual(
    [...new Float64Array(state.memory.buffer, state.scratchOffset, 2)],
    [-2.25, 3.5],
  );

  const taProto = Object.getPrototypeOf(Uint8Array.prototype);
  const savedSet = Object.getOwnPropertyDescriptor(taProto, "set");
  Object.defineProperty(taProto, "set", {
    value: function () {},
    configurable: true,
    writable: true,
  });
  try {
    const unset = env.__ks_v8_ta_subarray(3, 1, 3, 1, 12, 2 * U32 + 14);
    assert.ok(unset instanceof Uint8Array);
    assert.deepEqual([...unset], [20, 30]);
    assert.equal(state.memory[HOST_META_IDX + 8], 0x04000000 | 3 | (2 << 8));
  } finally {
    Object.defineProperty(taProto, "set", savedSet);
  }

  const savedSub = Object.getOwnPropertyDescriptor(taProto, "subarray");
  Object.defineProperty(taProto, "subarray", {
    value: function () {
      throw new Error("patched subarray");
    },
    configurable: true,
    writable: true,
  });
  try {
    state.memory[HOST_META_IDX + 9] = 0;
    const snap = env.__ks_v8_index_snapshot(3);
    assert.equal(snap, 3 | (8 << 8));
    assert.equal(state.memory[HOST_META_IDX + 8], 1 | 0x02000000);
    const mat = env.__ks_v8_ta_subarray(3, 2, 5, 2, 13, 2 * U32 + 15);
    assert.ok(mat instanceof Uint8Array);
    assert.deepEqual([...mat], [30, 40, 50]);
    assert.equal(state.memory[HOST_META_IDX + 9], 1);
    assert.equal(state.memory[HOST_META_IDX + 8], 0x02000000 | 3 | (3 << 8));
  } finally {
    Object.defineProperty(taProto, "subarray", savedSub);
  }
});

test("__ks_v8_ta_subarray bails cleanly on patched intrinsics, proxies and detached buffers", () => {
  const { env, state } = loadBridgePreamble();
  assert.equal(state.proxyTrackingActive, true);
  const taProto = Object.getPrototypeOf(Uint8Array.prototype);
  const taCtorBase = Object.getPrototypeOf(Uint8Array);
  const bytes = new Uint8Array([1, 2, 3, 4]);
  env.__ks_v8_mirror_set(1, bytes);
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 4);
  const assertBail = (preSlot, label) => {
    scratch[0] = 777;
    state.memory[HOST_META_IDX + 7] = 555;
    state.memory[HOST_META_IDX + 8] = 555;
    const v = env.__ks_v8_ta_subarray(1, 0, 2, 1, preSlot, 2 * U32 + preSlot);
    assert.equal(v, undefined, label);
    assert.equal(state.memory[HOST_META_IDX + 9], 2, label);
    assert.equal(state.memory[HOST_META_IDX + 4], 0, label);
    assert.equal(state.memory[HOST_META_IDX + 7], 0, label);
    assert.equal(state.memory[HOST_META_IDX + 8], 0, label);
    assert.equal(env.__ksV8Mirror[preSlot], undefined, label);
    assert.equal(scratch[0], 777, label);
  };

  const ok = env.__ks_v8_ta_subarray(1, 0, 2, 1, 2, 2 * U32 + 2);
  assert.ok(ok instanceof Uint8Array);
  assert.deepEqual([...ok], [1, 2]);
  env.__ksV8Mirror[2] = undefined;

  const savedSub = Object.getOwnPropertyDescriptor(taProto, "subarray");
  let patchedCalls = 0;
  Object.defineProperty(taProto, "subarray", {
    value: function () {
      patchedCalls += 1;
      return new Uint8Array(2);
    },
    configurable: true,
    writable: true,
  });
  try {
    assertBail(3, "patched subarray");
    assert.equal(patchedCalls, 0);
  } finally {
    Object.defineProperty(taProto, "subarray", savedSub);
  }

  let getterCalls = 0;
  const withGetter = new Uint8Array([1, 2, 3]);
  Object.defineProperty(withGetter, "subarray", {
    configurable: true,
    get() {
      getterCalls += 1;
      return taProto.subarray;
    },
  });
  env.__ks_v8_mirror_set(1, withGetter);
  assertBail(4, "own subarray getter");
  assert.equal(getterCalls, 0);

  const savedCtor = Object.getOwnPropertyDescriptor(Uint8Array.prototype, "constructor");
  Object.defineProperty(Uint8Array.prototype, "constructor", {
    value: function Fake() {},
    configurable: true,
    writable: true,
  });
  try {
    env.__ks_v8_mirror_set(1, bytes);
    assertBail(5, "patched constructor");
  } finally {
    Object.defineProperty(Uint8Array.prototype, "constructor", savedCtor);
  }

  let ctorGetter = 0;
  const ownCtor = new Uint8Array([1, 2]);
  Object.defineProperty(ownCtor, "constructor", {
    configurable: true,
    get() {
      ctorGetter += 1;
      return Uint8Array;
    },
  });
  env.__ks_v8_mirror_set(1, ownCtor);
  assertBail(6, "own constructor getter");
  assert.equal(ctorGetter, 0);

  let speciesCalls = 0;
  Object.defineProperty(Uint8Array, Symbol.species, {
    configurable: true,
    get() {
      speciesCalls += 1;
      return Uint8Array;
    },
  });
  try {
    env.__ks_v8_mirror_set(1, bytes);
    assertBail(7, "own constructor species");
    assert.equal(speciesCalls, 0);
  } finally {
    delete Uint8Array[Symbol.species];
  }

  const savedSpecies = Object.getOwnPropertyDescriptor(taCtorBase, Symbol.species);
  Object.defineProperty(taCtorBase, Symbol.species, {
    configurable: true,
    get() {
      speciesCalls += 1;
      return Uint8Array;
    },
  });
  try {
    env.__ks_v8_mirror_set(1, bytes);
    assertBail(8, "shared constructor species");
    assert.equal(speciesCalls, 0);
  } finally {
    Object.defineProperty(taCtorBase, Symbol.species, savedSpecies);
  }

  let trapCalls = 0;
  const proxy = new env.__ksProxyWrapper(bytes, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
    getPrototypeOf(t) {
      trapCalls += 1;
      return Object.getPrototypeOf(t);
    },
    getOwnPropertyDescriptor(t, k) {
      trapCalls += 1;
      return Object.getOwnPropertyDescriptor(t, k);
    },
    has(t, k) {
      trapCalls += 1;
      return k in t;
    },
  });
  env.__ks_v8_mirror_set(1, proxy);
  assertBail(9, "proxy typed array");
  assert.equal(trapCalls, 0);

  const detachedBuf = new ArrayBuffer(16);
  const detached = new Uint8Array(detachedBuf);
  structuredClone(detachedBuf, { transfer: [detachedBuf] });
  env.__ks_v8_mirror_set(1, detached);
  assertBail(10, "detached buffer");

  let lenGetter = 0;
  const ownLength = new Uint8Array([1, 2]);
  Object.defineProperty(ownLength, "length", {
    configurable: true,
    get() {
      lenGetter += 1;
      return 2;
    },
  });
  env.__ks_v8_mirror_set(1, ownLength);
  assertBail(11, "own length getter");
  assert.equal(lenGetter, 0);
});

test("__ks_v8_ta_set pristine views copy, re-snapshot dst and mark ran=0", () => {
  const { env, state } = loadBridgePreamble();
  const bytes = new Uint8Array(40);
  for (let i = 0; i < 40; i++) bytes[i] = i;
  env.__ks_v8_mirror_set(1, bytes);
  const view = bytes.subarray(0, 32);
  const src = bytes.subarray(24, 32);
  env.__ks_v8_mirror_set(2, view);
  env.__ks_v8_mirror_set(3, src);
  assert.equal(env.__ks_v8_ta_set(2, 3, 16, 1), 1);
  assert.equal(state.memory[HOST_META_IDX + 4], 0);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 3 | (32 << 8));
  assert.notEqual(state.memory[HOST_META_IDX + 7], 0);
  for (let i = 0; i < 8; i++) assert.equal(view[i + 16], 24 + i);
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 32);
  for (let i = 0; i < 32; i++) assert.equal(scratch[i], view[i]);

  const dst = new Uint16Array([0, 0, 0, 0]);
  const src16 = new Uint16Array([7, 8]);
  env.__ks_v8_mirror_set(4, dst);
  env.__ks_v8_mirror_set(5, src16);
  assert.equal(env.__ks_v8_ta_set(4, 5, 0, 0), 1);
  assert.deepEqual([...dst], [7, 8, 0, 0]);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 7 | (4 << 8));
  const scratch16 = new Float64Array(state.memory.buffer, state.scratchOffset, 4);
  assert.deepEqual([...scratch16], [7, 8, 0, 0]);

  const before = [...view];
  assert.equal(env.__ks_v8_ta_set(2, 3, 30, 1), 3);
  assert.equal(state.memory[HOST_META_IDX + 4], 1);
  const err = env.__ks_host_take_val();
  assert.ok(err instanceof RangeError);
  assert.deepEqual([...view], before);
});

test("__ks_v8_ta_set copies aliased subarray views sharing one buffer id", () => {
  const { env, state } = loadBridgePreamble();
  const bytes = new Uint8Array(96);
  for (let i = 0; i < 96; i++) bytes[i] = i;
  env.__ks_v8_mirror_set(1, bytes);
  const view = env.__ks_v8_ta_subarray(1, 0, 64, 1, 2, 2 * U32 + 2);
  const viewBufId = state.memory[HOST_META_IDX + 7];
  const src = env.__ks_v8_ta_subarray(1, 64, 80, 1, 3, 2 * U32 + 3);
  const srcBufId = state.memory[HOST_META_IDX + 7];
  assert.notEqual(viewBufId, 0);
  assert.equal(viewBufId, srcBufId);
  assert.equal(env.__ks_v8_ta_set(2, 3, 16, 1), 1);
  assert.equal(state.memory[HOST_META_IDX + 7], viewBufId);
  assert.equal(state.memory[HOST_META_IDX + 8], 0x06000000 | 3 | (64 << 8));
  const expected = Array.from({ length: 16 }, (_, i) => 64 + i);
  assert.deepEqual([...bytes.subarray(16, 32)], expected);
  assert.deepEqual([...view.subarray(16, 32)], expected);
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 64);
  for (let i = 0; i < 64; i++) assert.equal(scratch[i], view[i]);
});

test("__ks_v8_ta_set bails cleanly on patched set and proxies", () => {
  const { env, state } = loadBridgePreamble();
  assert.equal(state.proxyTrackingActive, true);
  const taProto = Object.getPrototypeOf(Uint8Array.prototype);
  const makeViews = () => {
    const dst = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]);
    const src = new Uint8Array([9, 10]);
    return [dst, src];
  };
  let views = makeViews();
  let dst = views[0];
  let src = views[1];
  env.__ks_v8_mirror_set(1, dst);
  env.__ks_v8_mirror_set(2, src);
  const scratch = new Float64Array(state.memory.buffer, state.scratchOffset, 8);
  const assertBail = (label) => {
    scratch[0] = 777;
    state.memory[HOST_META_IDX + 7] = 555;
    state.memory[HOST_META_IDX + 8] = 555;
    const before = [...dst];
    assert.equal(env.__ks_v8_ta_set(1, 2, 2, 1), 2, label);
    assert.equal(state.memory[HOST_META_IDX + 4], 0, label);
    assert.equal(state.memory[HOST_META_IDX + 7], 0, label);
    assert.equal(state.memory[HOST_META_IDX + 8], 0, label);
    assert.equal(scratch[0], 777, label);
    assert.deepEqual([...dst], before, label);
  };

  assert.equal(env.__ks_v8_ta_set(1, 2, 2, 1), 1);
  assert.deepEqual([...dst], [1, 2, 9, 10, 5, 6, 7, 8]);

  const savedSet = Object.getOwnPropertyDescriptor(taProto, "set");
  let patchedCalls = 0;
  Object.defineProperty(taProto, "set", {
    value: function () {
      patchedCalls += 1;
      return undefined;
    },
    configurable: true,
    writable: true,
  });
  try {
    views = makeViews();
    dst = views[0];
    src = views[1];
    env.__ks_v8_mirror_set(1, dst);
    env.__ks_v8_mirror_set(2, src);
    assertBail("patched set");
    assert.equal(patchedCalls, 0);
  } finally {
    Object.defineProperty(taProto, "set", savedSet);
  }

  let setterGetterCalls = 0;
  views = makeViews();
  dst = views[0];
  src = views[1];
  Object.defineProperty(dst, "set", {
    configurable: true,
    get() {
      setterGetterCalls += 1;
      return savedSet.value;
    },
  });
  env.__ks_v8_mirror_set(1, dst);
  env.__ks_v8_mirror_set(2, src);
  assertBail("own set getter");
  assert.equal(setterGetterCalls, 0);

  let trapCalls = 0;
  views = makeViews();
  dst = views[0];
  src = views[1];
  const dstProxy = new env.__ksProxyWrapper(dst, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
    getPrototypeOf(t) {
      trapCalls += 1;
      return Object.getPrototypeOf(t);
    },
  });
  env.__ks_v8_mirror_set(1, dstProxy);
  env.__ks_v8_mirror_set(2, src);
  assertBail("proxy dst");
  assert.equal(trapCalls, 0);

  const srcProxy = new env.__ksProxyWrapper(src, {
    get(t, k) {
      trapCalls += 1;
      return t[k];
    },
    getPrototypeOf(t) {
      trapCalls += 1;
      return Object.getPrototypeOf(t);
    },
  });
  env.__ks_v8_mirror_set(1, dst);
  env.__ks_v8_mirror_set(2, srcProxy);
  assertBail("proxy src");
  assert.equal(trapCalls, 0);
});

test("accessor fast-path trap plans serve get and set without crossings and retry cleanly", () => {
  const { env, state } = loadPlanEnv();
  state.memory[LEASE_EPOCH_IDX] = 5;
  const handle = 41;
  const shell = targetForHandle(env, handle);
  env.__ks_v8_key_set(1, "x");
  const xKey = internKeyId(env, "x");
  const lease = env.__ksLeaseEnsure(handle);
  assert.ok(lease);
  assert.equal(lease.epoch, 5);
  lease.flags = {};
  lease.vals = {};
  const attached = env.__ksAttachShellLease(shell, handle, undefined);
  assert.equal(attached, lease);
  const epoch = 5;
  const makePlan = (value, flags = 0) => {
    writeSmallPlan(state, {
      regCount: 1,
      consts: [value],
      flags,
      steps: [
        [2, 0, 0, 0],
        [37, 0, 0, 0],
      ],
    });
    const plan = env.__ksDecodeSmallPlan(epoch);
    assert.ok(plan);
    return plan;
  };
  lease.accGet = {};
  lease.accSet = {};
  lease.flags[xKey] = 128;
  lease.accGet[xKey] = makePlan(42);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapGet(shell, "x", undefined), 42);
  assert.equal(state.calls.filter((c) => c.name === "shimGetId").length, 0);

  lease.accSet[xKey] = makePlan(0);
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "x", 17, undefined), true);
  assert.equal(state.calls.filter((c) => c.name === "shimSetId").length, 0);
  assert.equal(state.calls.filter((c) => c.name === "shimSet").length, 0);

  const staleGet = makePlan(42, 4);
  staleGet.envEpoch = epoch + 1;
  lease.accGet[xKey] = staleGet;
  lease.flags[xKey] = 128;
  let gets = 0;
  state.fns.shimGetId = () => {
    gets += 1;
    setLeaseFlags(state, 1024 | 32);
    return 7;
  };
  assert.equal(env.__ksBridgeTrapGet(shell, "x", undefined), 7);
  assert.equal(gets, 1);
  assert.equal(lease.accGet[xKey], undefined);

  const staleSet = makePlan(0, 4);
  staleSet.envEpoch = epoch + 1;
  lease.accSet[xKey] = staleSet;
  lease.flags[xKey] = 128;
  let sets = 0;
  state.fns.shimSetId = () => {
    sets += 1;
    return 1;
  };
  state.calls.length = 0;
  assert.equal(env.__ksBridgeTrapSet(shell, "x", 23, undefined), true);
  assert.equal(sets, 1);
  assert.equal(lease.accSet[xKey], undefined);
});

test("v8 probe fn plan deduplicates identical sources across fresh closures", () => {
  const { env, state } = loadBridgePreamble({ ascii: true });
  env.__ks_v8_key_set(1, "add");
  env.__ks_v8_key_set(2, "total");
  let firstAddId = 0;
  let firstTotalId = 0;
  for (let i = 0; i < 80; i++) {
    const obj = {
      add(a, b) {
        return (a + b) | 0;
      },
    };
    class C {
      total() {
        return (this.a * 3 + this.b * 7) | 0;
      }
    }
    const inst = new C();
    env.__ks_v8_mirror_set(10, obj);
    env.__ks_v8_mirror_set(11, inst);
    const rAdd = env.__ks_v8_probe_fn_plan(10, 1, 0);
    const rTotal = env.__ks_v8_probe_fn_plan(11, 2, 0);
    if (i === 0) {
      assert.ok(rAdd < 0);
      assert.ok(rTotal < 0);
      firstAddId = -rAdd;
      firstTotalId = -rTotal;
      assert.notEqual(firstAddId, firstTotalId);
    } else {
      assert.equal(rAdd, firstAddId);
      assert.equal(rTotal, firstTotalId);
    }
  }
  const other = {
    add(a, b) {
      return (a - b) | 0;
    },
  };
  env.__ks_v8_mirror_set(12, other);
  const rOther = env.__ks_v8_probe_fn_plan(12, 1, 0);
  assert.ok(rOther < 0);
  assert.notEqual(-rOther, firstAddId);
  assert.equal(state.memory[HOST_META_IDX + 4] > 0, true);
});
