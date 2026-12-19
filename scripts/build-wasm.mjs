#!/usr/bin/env node
// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync, execSync } from "node:child_process";
import {
  writeFileSync,
  readFileSync,
  rmSync,
  statSync,
  readdirSync,
  existsSync,
  mkdirSync,
  renameSync,
} from "node:fs";
import { copyFileSync } from "node:fs";
import { dirname, resolve, join } from "node:path";
import { fileURLToPath } from "node:url";
import { getPatchedVendorCrates } from "./get-patched-vendor-crates.mjs";
import { WASM_BINDGEN_VERSION, getWasmBindgen } from "./get-wasm-bindgen.mjs";
import { getWasmOpt } from "./wasm-opt.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const CORE_DIR = resolve(ROOT, "packages/core");
function pathOption(flag) {
  const at = process.argv.indexOf(flag);
  if (at === -1) return null;
  const value = process.argv[at + 1];
  if (!value || value.startsWith("--")) throw new Error(`${flag} requires a path`);
  return resolve(value);
}

const postprocessWasm = pathOption("--postprocess");
const PKG_DIR = pathOption("--out-dir") ?? resolve(CORE_DIR, "pkg");
const WASM_OUT = resolve(PKG_DIR, "kitesurf_core_bg.wasm");
const PKG_OUTPUTS = [
  WASM_OUT,
  resolve(PKG_DIR, "kitesurf_core.js"),
  resolve(PKG_DIR, "kitesurf_core.glue.js"),
  resolve(PKG_DIR, "kitesurf_core.glue.d.ts"),
];
const SELF = resolve(dirname(fileURLToPath(import.meta.url)), "build-wasm.mjs");

const inCI = Boolean(process.env.CI);

const reuseWasm = Boolean(process.env.KITESURF_REUSE_WASM);

// Bazel compiles the wasm itself (rules_rust) and hands this script the raw wasm:
// only the post-passes run, with the tools named by WASM_BINDGEN_BIN/WASM_OPT_BIN.
const memprof = process.argv.includes("--memprof");
if (process.env.KITESURF_MEMPROF && !memprof) {
  console.error("[build-wasm] use `pnpm run build:wasm:memprof` for the Bazel memprof build");
  process.exit(2);
}
if (memprof && !postprocessWasm) {
  console.error("[build-wasm] memprof requires Bazel's --postprocess wasm input");
  process.exit(2);
}
if (postprocessWasm && !process.env.WASM_BINDGEN_BIN) {
  console.error("[build-wasm] --postprocess requires WASM_BINDGEN_BIN");
  process.exit(2);
}

const lastWasMemprof = existsSync(resolve(PKG_DIR, "kitesurf_core_bg.wasm.memprof.json"));
// A staged memprof wasm shares this package path and must not be reused as the normal wasm.
const force = process.argv.includes("--force") || inCI || memprof || lastWasMemprof;

function shouldRebuild() {
  if (force) return true;
  for (const out of PKG_OUTPUTS) {
    if (!existsSync(out)) return true;
  }
  const wasmMtime = statSync(WASM_OUT).mtimeMs;

  const inputs = [
    resolve(CORE_DIR, "Cargo.toml"),
    resolve(ROOT, "Cargo.toml"),
    resolve(ROOT, "Cargo.lock"),
    resolve(CORE_DIR, ".cargo/config.toml"),
    resolve(ROOT, "rust-toolchain.toml"),
    SELF,
    resolve(dirname(SELF), "get-patched-vendor-crates.mjs"),
    resolve(dirname(SELF), "get-wasm-bindgen.mjs"),
    resolve(ROOT, "scripts/wasm-bindgen/Cargo.toml"),
    resolve(ROOT, "scripts/wasm-bindgen/src/main.rs"),
  ];
  function walkPatches(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) walkPatches(full);
      else if (entry.isFile() && entry.name.endsWith(".patch")) inputs.push(full);
    }
  }
  walkPatches(resolve(dirname(SELF), "patches"));
  function walkVendor(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (entry.name === ".git") continue;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) walkVendor(full);
      else if (entry.isFile()) inputs.push(full);
    }
  }
  const vendorRoot = resolve(CORE_DIR, "target/vendor-patched");
  if (existsSync(vendorRoot)) walkVendor(vendorRoot);
  function walk(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && entry.name.endsWith(".rs")) inputs.push(full);
    }
  }
  walk(resolve(CORE_DIR, "src"));

  for (const path of inputs) {
    try {
      if (statSync(path).mtimeMs > wasmMtime) return true;
    } catch {
      return true;
    }
  }
  return false;
}

if (!postprocessWasm && reuseWasm && existsSync(WASM_OUT)) {
  console.log(
    `[build-wasm] KITESURF_REUSE_WASM=1 and ${WASM_OUT} present — reusing pre-staged pkg/`,
  );
  process.exit(0);
}

if (!postprocessWasm) {
  // Materialise first so Cargo patch paths exist even when the mtime check skips wasm.
  const vendorPaths = getPatchedVendorCrates();
  console.log("[build-wasm] vendor patches materialised: " + Object.keys(vendorPaths).join(", "));

  if (!shouldRebuild()) {
    console.log("[build-wasm] up to date (use --force to rebuild)");
    process.exit(0);
  }

  if (inCI) {
    console.log("[build-wasm] CI=1 detected, forcing full rebuild");
  }
}

const wasmBindgen = postprocessWasm ? resolve(process.env.WASM_BINDGEN_BIN) : getWasmBindgen();
console.log(`[build-wasm] using wasm-bindgen ${WASM_BINDGEN_VERSION} at ${wasmBindgen}`);

const cargoCmd = "cargo build --release --target wasm32-unknown-unknown --lib";
if (!postprocessWasm) {
  console.log(`[build-wasm] ${cargoCmd}`);
  execSync(cargoCmd, {
    cwd: CORE_DIR,
    stdio: "inherit",
    env: { ...process.env, CARGO_TARGET_DIR: resolve(CORE_DIR, "target") },
  });
}

const cargoWasm =
  postprocessWasm ?? resolve(CORE_DIR, "target/wasm32-unknown-unknown/release/kitesurf_core.wasm");
if (!existsSync(cargoWasm)) {
  console.error(`[build-wasm] expected ${cargoWasm} after cargo build`);
  process.exit(1);
}
mkdirSync(PKG_DIR, { recursive: true });
// Preserve the package BUILD file that rules_js needs; the Bazel action supplies
// empty generated outputs.
if (!postprocessWasm) {
  for (const entry of existsSync(PKG_DIR) ? readdirSync(PKG_DIR) : []) {
    if (entry !== "BUILD.bazel") rmSync(resolve(PKG_DIR, entry), { recursive: true, force: true });
  }
}
console.log("[build-wasm] wasm-bindgen --target web --typescript");
execFileSync(
  wasmBindgen,
  [
    cargoWasm,
    "--out-dir",
    PKG_DIR,
    "--out-name",
    "kitesurf_core",
    "--target",
    "web",
    "--typescript",
  ],
  {
    cwd: CORE_DIR,
    stdio: "inherit",
  },
);

// This tracked manifest lets pnpm resolve core before the ignored wasm outputs exist.
const pkgJson = {
  name: "kitesurf-core",
  type: "module",
  description: "Wasm core for kitesurf: DOM data plane + Stylo + Blitz render.",
  version: "0.0.1",
  license: "Apache-2.0",
  files: ["kitesurf_core_bg.wasm", "kitesurf_core.js", "kitesurf_core.d.ts"],
  main: "kitesurf_core.js",
  types: "kitesurf_core.d.ts",
  sideEffects: ["./snippets/*"],
};
// Bazel uses the committed package manifest and checks it for drift.
if (!postprocessWasm) {
  console.log("[build-wasm] emit package.json");
  writeFileSync(resolve(PKG_DIR, "package.json"), JSON.stringify(pkgJson, null, 2) + "\n");
}

if (memprof) {
  console.log("[build-wasm] memprof: skipping wasm-opt post-pass");
} else {
  const WASM_OPT = postprocessWasm ? resolve(process.env.WASM_OPT_BIN) : getWasmOpt();
  if (postprocessWasm && !existsSync(WASM_OPT)) throw new Error(`no wasm-opt at ${WASM_OPT}`);
  if (WASM_OPT && existsSync(WASM_OPT)) {
    console.log("[build-wasm] wasm-opt -O3 " + WASM_OPT);
    const beforeBytes = statSync(WASM_OUT).size;
    // Keep optimizer features aligned with Cargo's wasm target flags.
    execFileSync(
      WASM_OPT,
      [
        "-O3",
        "-g",
        // Unlimited single-caller inlining merged cold helpers (`Realm::create`, `host_trap_get`,
        // `next_no_skip`) into hot Boa functions; 150 cut cold/parse CPU for +1.9 KB gzip-9.
        "--one-caller-inline-max-function-size=150",
        "--enable-simd",
        "--enable-bulk-memory",
        "--enable-nontrapping-float-to-int",
        "--enable-sign-ext",
        "--enable-exception-handling",
        WASM_OUT,
        "-o",
        `${WASM_OUT}.opt`,
      ],
      { cwd: CORE_DIR, stdio: "inherit" },
    );
    renameSync(`${WASM_OUT}.opt`, WASM_OUT);
    const afterBytes = statSync(WASM_OUT).size;
    const pct = (((beforeBytes - afterBytes) / beforeBytes) * 100).toFixed(1);
    console.log(`[build-wasm] wasm-opt: ${beforeBytes} → ${afterBytes} bytes (-${pct}%)`);
  } else {
    console.log(`[build-wasm] wasm-opt not found at ${WASM_OPT} — skipping post-pass`);
  }
}

if (memprof) {
  const rewriterBin = process.env.MEMPROF_REWRITER_BIN;
  if (!rewriterBin) throw new Error("--memprof requires MEMPROF_REWRITER_BIN");
  const rewriter = resolve(rewriterBin);
  if (!existsSync(rewriter)) throw new Error(`memprof-rewriter not found at ${rewriter}`);
  console.log("[build-wasm] memprof: instrumenting wasm");
  const instrumented = `${WASM_OUT}.memprof`;
  execFileSync(rewriter, [WASM_OUT, instrumented], { stdio: "inherit" });
  renameSync(instrumented, WASM_OUT);
  renameSync(`${instrumented}.memprof.json`, `${WASM_OUT}.memprof.json`);
  console.log("[build-wasm] memprof: wrote instrumented wasm + manifest");
}

console.log("[build-wasm] post-pass: hide fetchResource bridge");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// HIDDEN-BRIDGE-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const BRIDGE_PREAMBLE =
      "// HIDDEN-BRIDGE-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" +
      "// Module-private capture of the JS-side fetchResource bridge.\n" +
      "// Set exactly once by the bootstrap path via\n" +
      "// __setBridgeFetchResource(fn) before initSync(wasm). After\n" +
      "// that the wasm-bindgen imports object calls through this\n" +
      "// binding instead of via globalThis, which means page JS has\n" +
      "// no reachable handle to override or call it.\n" +
      "let __bridgeFetchResource = null;\n" +
      "export function __setBridgeFetchResource(fn) {\n" +
      '  if (typeof fn !== "function") {\n' +
      "    throw new TypeError(\n" +
      '      "__setBridgeFetchResource: fn must be a function",\n' +
      "    );\n" +
      "  }\n" +
      "  __bridgeFetchResource = fn;\n" +
      "}\n";
    const LEGACY_CALL = "globalThis.__ks_state.fetchResource(";
    if (!original.includes(LEGACY_CALL)) {
      console.error(
        "[build-wasm] FATAL: expected " +
          JSON.stringify(LEGACY_CALL) +
          " in glue but didn't find it. wasm-bindgen codegen shape " +
          "may have changed; revisit the post-pass.",
      );
      process.exit(1);
    }
    const replaced = original.replace(
      LEGACY_CALL,
      "(__bridgeFetchResource ? __bridgeFetchResource : (() => {}))( ",
    );
    if (replaced === original) {
      console.error(
        "[build-wasm] FATAL: bridge replacement failed (string.replace " +
          "returned identical content)",
      );
      process.exit(1);
    }
    writeFileSync(gluePath, BRIDGE_PREAMBLE + replaced);
    console.log("[build-wasm]   rewrote " + LEGACY_CALL + " → closure");
  }

  const dtsPath = resolve(PKG_DIR, "kitesurf_core.d.ts");
  const dtsOriginal = readFileSync(dtsPath, "utf8");
  if (!dtsOriginal.includes("__setBridgeFetchResource")) {
    const appendix =
      "\n// HIDDEN-BRIDGE-MARKER-v1 — appended by build-wasm.mjs.\n" +
      "// Bootstrap path calls this once, before initSync(wasm), with\n" +
      "// the JS-side implementation of the wasm → JS fetchResource\n" +
      "// bridge. See packages/core/src/resources/net.rs + the rationale in\n" +
      "// the post-pass block in scripts/build-wasm.mjs.\n" +
      "export declare function __setBridgeFetchResource(\n" +
      "  fn: (request_id: number, url: string, kind: string) => void,\n" +
      "): void;\n";
    writeFileSync(dtsPath, dtsOriginal + appendix);
  }
}

// Every trap (stack overflow, OOM, unreachable) poisons the module on this one glue path, including
// async tasks. Hand the trap to PageScript there, so it can end the page instead of hanging.
console.log("[build-wasm] post-pass: terminated hook");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// TERMINATED-HOOK-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const FLAG_STORE = "getInt32ArrayMemory0()[__wbg_terminated_addr] = 1;";
    const at = original.indexOf(FLAG_STORE);
    const preamble =
      "// TERMINATED-HOOK-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" +
      "let __ksOnTerminated = null;\n" +
      "export function __setOnTerminated(fn) {\n" +
      "  __ksOnTerminated = fn;\n" +
      "}\n";
    if (memprof && !original.includes("function __wbg_handle_catch(")) {
      // panic=abort has no terminate path; preserve the setter expected by PageScript.
      writeFileSync(gluePath, preamble + original);
      console.log("[build-wasm]   memprof: no terminate path to hook (panic=abort)");
    } else if (
      at < 0 ||
      original.indexOf(FLAG_STORE, at + 1) >= 0 ||
      !original.includes("function __wbg_handle_catch(e) {")
    ) {
      console.error(
        "[build-wasm] FATAL: expected one " +
          JSON.stringify(FLAG_STORE) +
          " in __wbg_handle_catch; wasm-bindgen's terminate path changed, revisit the post-pass.",
      );
      process.exit(1);
    } else {
      const hook = " try { if (__ksOnTerminated) __ksOnTerminated(e); } catch (_) {}";
      const end = at + FLAG_STORE.length;
      writeFileSync(gluePath, preamble + original.slice(0, end) + hook + original.slice(end));
      console.log("[build-wasm]   hooked __wbg_handle_catch");
    }
  }
}

// passArray8ToWasm0 copies caller bytes into wasm memory through the cached Uint8Array view's
// `set` and constructs that view from the global constructor. Both are ordinary property
// lookups, so a page that replaced them would receive the bytes — including selector text from
// a sheet it cannot read. Capture the natives at module load and copy through them.
console.log("[build-wasm] post-pass: capture typed-array copy intrinsics");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// TYPED-COPY-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const preamble =
      "// TYPED-COPY-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" +
      "// Module-private captures: page JS must not be able to observe the bytes copied into\n" +
      "// wasm memory, nor supply the view they are copied through.\n" +
      "const __ksReflectApply = Reflect.apply;\n" +
      "const __ksUint8Array = Uint8Array;\n" +
      "const __ksUint32Array = Uint32Array;\n" +
      "const __ksUint8ArraySet = Uint8Array.prototype.set;\n";
    const VIEW = "cachedUint8ArrayMemory0 = new Uint8Array(wasm.memory.buffer);";
    const COPY = "getUint8ArrayMemory0().set(arg, ptr / 1);";
    const U32_VIEW = "cachedUint32ArrayMemory0 = new Uint32Array(wasm.memory.buffer);";
    if (
      !original.includes(VIEW) ||
      original.indexOf(VIEW) !== original.lastIndexOf(VIEW) ||
      !original.includes(COPY) ||
      original.indexOf(COPY) !== original.lastIndexOf(COPY) ||
      !original.includes(U32_VIEW) ||
      original.indexOf(U32_VIEW) !== original.lastIndexOf(U32_VIEW)
    ) {
      console.error(
        "[build-wasm] FATAL: expected one " +
          JSON.stringify(VIEW) +
          ", one " +
          JSON.stringify(COPY) +
          " and one " +
          JSON.stringify(U32_VIEW) +
          "; wasm-bindgen's typed-array copy path changed, revisit the post-pass.",
      );
      process.exit(1);
    }
    const replaced = original
      .replace(VIEW, "cachedUint8ArrayMemory0 = new __ksUint8Array(wasm.memory.buffer);")
      .replace(
        COPY,
        "__ksReflectApply(__ksUint8ArraySet, getUint8ArrayMemory0(), [arg, ptr / 1]);",
      )
      .replace(
        U32_VIEW,
        "cachedUint32ArrayMemory0 = new __ksUint32Array(wasm.memory.buffer);",
      );
    writeFileSync(gluePath, preamble + replaced);
    console.log("[build-wasm]   captured Uint8Array + set for passArray8ToWasm0 and Uint32Array");
  }
}

// The futures executor queues its run loop once and waits for that microtask. A page polyfill
// of queueMicrotask that never runs it would leave every wasm future unpolled for good.
console.log("[build-wasm] post-pass: capture queueMicrotask for the futures executor");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// QUEUE-MICROTASK-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const preamble =
      "// QUEUE-MICROTASK-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" +
      "// Captured before page JS runs, so the executor never queues through a page polyfill.\n" +
      'const __ksQueueMicrotask = typeof queueMicrotask === "function"' +
      " ? queueMicrotask.bind(globalThis) : null;\n";
    const CALL = /(__wbg_queueMicrotask_[0-9a-f]+: function\(arg0\) \{\s*)queueMicrotask\(arg0\);/g;
    const calls = original.match(CALL) ?? [];
    if (calls.length !== 1) {
      console.error(
        "[build-wasm] FATAL: expected one queueMicrotask(arg0) import, found " +
          calls.length +
          "; wasm-bindgen's futures queue changed, revisit the post-pass.",
      );
      process.exit(1);
    }
    const replaced = original.replace(CALL, "$1(__ksQueueMicrotask ?? queueMicrotask)(arg0);");
    writeFileSync(gluePath, preamble + replaced);
    console.log("[build-wasm]   captured queueMicrotask for the futures executor");
  }
}

console.log("[build-wasm] post-pass: direct bridge trampolines");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// BRIDGE-TRAMP-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else if (!original.includes("export function ks_bridge_call0(")) {
    console.error(
      "[build-wasm] FATAL: expected export function ks_bridge_call0( in glue; " +
        "wasm-bindgen codegen shape may have changed, revisit the post-pass.",
    );
    process.exit(1);
  } else {
    const preamble = `// BRIDGE-TRAMP-MARKER-v1 — see scripts/build-wasm.mjs post-pass
// Module-private direct bridge trampolines: fixed arity crosses a kind tag and unboxed number.
const __ksBridgeGlobal = globalThis;
const __ksProxyCtor = Proxy;
const __ksFinalRegCtor = typeof FinalizationRegistry === "function" ? FinalizationRegistry : null;
const __ksFrRegister = __ksFinalRegCtor ? __ksFinalRegCtor.prototype.register : null;
let __ksSharedHandler;
let __ksFinalReg;
function __ks_bridge_set_handler(handler) {
  __ksSharedHandler = handler;
}
function __ks_bridge_set_fr(registry) {
  if (!__ksWeakRefCtor || !__ksFrRegister ||
      __ksReflectGetProto(registry) !== __ksFinalRegCtor.prototype) return false;
  __ksFinalReg = registry;
  return true;
}
const __ksBridgeApply = Reflect.apply;
const __ksWeakMapCtor = WeakMap;
const __ksWmGet = WeakMap.prototype.get;
const __ksWmSet = WeakMap.prototype.set;
const __ksWmHas = WeakMap.prototype.has;
const __ksWmDelete = WeakMap.prototype.delete;
const __ksWsHas = WeakSet.prototype.has;
const __ksWsAdd = WeakSet.prototype.add;
const __ksWsDelete = WeakSet.prototype.delete;
const __ksMapGet = Map.prototype.get;
const __ksMapSet = Map.prototype.set;
const __ksMapHas = Map.prototype.has;
const __ksMapDelete = Map.prototype.delete;
const __ksMapClear = Map.prototype.clear;
const __ksMapForEach = Map.prototype.forEach;
const __ksSetAdd = Set.prototype.add;
const __ksSetHas = Set.prototype.has;
const __ksSetDelete = Set.prototype.delete;
const __ksSetClear = Set.prototype.clear;
const __ksSetForEach = Set.prototype.forEach;
const __ksReflectOwnKeys = Reflect.ownKeys;
const __ksGetOwnPropNames = Object.getOwnPropertyNames;
const __ksReflectGopd = Reflect.getOwnPropertyDescriptor;
const __ksArrayJoin = Array.prototype.join;
const __ksArraySlice = Array.prototype.slice;
const __ksStrIndexOf = String.prototype.indexOf;
const __ksCharCodeAt = String.prototype.charCodeAt;
const __ksHasOwn = Object.prototype.hasOwnProperty;
const __ksFromCharCode = String.fromCharCode;
const __ksOrigMath = Math;
const __ksMathImul = Math.imul;
const __ksNul = __ksBridgeApply(__ksFromCharCode, undefined, [0]);
const __ksMark = __ksBridgeApply(__ksFromCharCode, undefined, [1]);
const __ksMark2 = __ksBridgeApply(__ksFromCharCode, undefined, [2]);
const __ksReflectGet = Reflect.get;
const __ksReflectSet = Reflect.set;
const __ksMapSizeGet = __ksReflectGopd(Map.prototype, "size").get;
const __ksSetSizeGet = __ksReflectGopd(Set.prototype, "size").get;
const __ksReflectDefine = Reflect.defineProperty;
const __ksReflectGetProto = Reflect.getPrototypeOf;
const __ksReflectSetProto = Reflect.setPrototypeOf;
const __ksReflectHas = Reflect.has;
const __ksReflectDelete = Reflect.deleteProperty;
const __ksReflectIsExtensible = Reflect.isExtensible;
const __ksObjectProto = Object.prototype;
const __ksObjectKeys = Object.keys;
const __ksArrayBufferIsView = ArrayBuffer.isView;
const __ksBigInt64Proto = typeof BigInt64Array === "function" ? BigInt64Array.prototype : null;
const __ksBigUint64Proto = typeof BigUint64Array === "function" ? BigUint64Array.prototype : null;
const __ksFnCall = Function.prototype.call;
const __ksFnBind = Function.prototype.bind;
const __ksDirectCall = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksFnCall]);
const __ksGetOwnPropDesc = Object.getOwnPropertyDescriptor;
const __ksTaSubarray = Uint8Array.prototype.subarray;
const __ksReflectConstruct = Reflect.construct;
const __ksArrIsArray = Array.isArray;
const __ksArrProto = Array.prototype;
const __ksNumberIsSafeInteger = Number.isSafeInteger;
const __ksTaProto = __ksReflectGetProto(Uint8Array.prototype);
const __ksTaProtoF32 = Float32Array.prototype;
const __ksTaProtoI32 = Int32Array.prototype;
const __ksTaProtoU8 = Uint8Array.prototype;
const __ksTaProtoU32 = Uint32Array.prototype;
const __ksTaProtoF64 = Float64Array.prototype;
const __ksTaProtoI8 = Int8Array.prototype;
const __ksTaProtoU16 = Uint16Array.prototype;
const __ksTaProtoI16 = Int16Array.prototype;
const __ksTaProtoClamped = Uint8ClampedArray.prototype;
const __ksTaByteLengthGet = __ksGetOwnPropDesc(__ksTaProto, "byteLength").get;
const __ksTaLengthGet = __ksGetOwnPropDesc(__ksTaProto, "length").get;
const __ksTaByteOffsetGet = __ksGetOwnPropDesc(__ksTaProto, "byteOffset").get;
const __ksTaBufferGet = __ksGetOwnPropDesc(__ksTaProto, "buffer").get;
const __ksU8ArrayCtor = Uint8Array;
const __ksU16ArrayCtor = Uint16Array;
const __ksTextEncoder = typeof TextEncoder === "function" ? new TextEncoder() : null;
const __ksEncodeInto = __ksTextEncoder ? TextEncoder.prototype.encodeInto : null;
const __ksUtf8Decoder = typeof TextDecoder === "function" ? new TextDecoder("utf-8") : null;
const __ksUtf16Decoder =
  typeof TextDecoder === "function" ? new TextDecoder("utf-16le", { ignoreBOM: true }) : null;
const __ksDecode = __ksUtf8Decoder ? TextDecoder.prototype.decode : null;
const __ksAbDetachedDesc = __ksGetOwnPropDesc(ArrayBuffer.prototype, "detached");
const __ksAbDetachedGet =
  __ksAbDetachedDesc && typeof __ksAbDetachedDesc.get === "function"
    ? __ksAbDetachedDesc.get
    : null;
const __ksAbResizableDesc = __ksGetOwnPropDesc(ArrayBuffer.prototype, "resizable");
const __ksAbResizableGet =
  __ksAbResizableDesc && typeof __ksAbResizableDesc.get === "function"
    ? __ksAbResizableDesc.get
    : null;
const __ksSabProto = typeof SharedArrayBuffer === "function" ? SharedArrayBuffer.prototype : null;
const __ksSabGrowableDesc = __ksSabProto ? __ksGetOwnPropDesc(__ksSabProto, "growable") : undefined;
const __ksSabGrowableGet =
  __ksSabGrowableDesc && typeof __ksSabGrowableDesc.get === "function"
    ? __ksSabGrowableDesc.get
    : null;
const __ksArrayBufferProto = ArrayBuffer.prototype;
const __ksF32ArrayCtor = Float32Array;
const __ksF64ArrayCtor = Float64Array;
const __ksI32ArrayCtor = Int32Array;
const __ksU32ArrayCtor = Uint32Array;
const __ksI8ArrayCtor = Int8Array;
const __ksI16ArrayCtor = Int16Array;
const __ksClampedArrayCtor = Uint8ClampedArray;
const __ksIdxCtors = [
  null,
  __ksF32ArrayCtor,
  __ksI32ArrayCtor,
  __ksU8ArrayCtor,
  __ksU32ArrayCtor,
  __ksF64ArrayCtor,
  __ksI8ArrayCtor,
  __ksU16ArrayCtor,
  __ksI16ArrayCtor,
  __ksClampedArrayCtor,
];
const __ksArrBufCtor = ArrayBuffer;
const __ksTaCtorBase = __ksReflectGetProto(Uint8Array);
const __ksSymSpecies = Symbol.species;
const __ksTaSubarrayDesc = __ksReflectGopd(__ksTaProto, "subarray");
const __ksOrigTaSubarray = __ksTaSubarrayDesc ? __ksTaSubarrayDesc.value : undefined;
const __ksTaSetDesc = __ksReflectGopd(__ksTaProto, "set");
const __ksOrigTaSet = __ksTaSetDesc ? __ksTaSetDesc.value : undefined;
const __ksTaSpeciesDesc = __ksReflectGopd(__ksTaCtorBase, __ksSymSpecies);
const __ksOrigTaSpeciesGet = __ksTaSpeciesDesc ? __ksTaSpeciesDesc.get : undefined;
const __ksTaCtors = [
  null,
  __ksF32ArrayCtor,
  __ksI32ArrayCtor,
  __ksU8ArrayCtor,
  __ksU32ArrayCtor,
  __ksF64ArrayCtor,
  __ksI8ArrayCtor,
  __ksU16ArrayCtor,
  __ksI16ArrayCtor,
  __ksClampedArrayCtor,
];
const __ksF64BitsBuf = new __ksArrBufCtor(8);
const __ksF64Bits = new __ksF64ArrayCtor(__ksF64BitsBuf);
const __ksF64Words = new __ksU32ArrayCtor(__ksF64BitsBuf);
const __ksStrIndexOfFn = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksStrIndexOf]);
const __ksArrayJoinFn = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksArrayJoin]);
const __ksArraySliceFn = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksArraySlice]);
const __ksHasOwnFn = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksHasOwn]);
const __ksObjectCreate = Object.create;
const __ksSmallIdxObj = __ksObjectCreate(null);
for (let __ksSmallIdxI = 0; __ksSmallIdxI < 256; __ksSmallIdxI++) {
  __ksSmallIdxObj["" + __ksSmallIdxI] = __ksSmallIdxI;
}
const __ksMapCtor = Map;
const __ksSetCtor = Set;
const __ksPrivDesc = __ksObjectCreate(null);
__ksPrivDesc.value = undefined;
__ksPrivDesc.writable = false;
__ksPrivDesc.enumerable = false;
__ksPrivDesc.configurable = false;
const __ksPrivGetterDesc = __ksObjectCreate(null);
__ksPrivGetterDesc.get = undefined;
__ksPrivGetterDesc.enumerable = false;
__ksPrivGetterDesc.configurable = false;
function __ksPrivProp(obj, name, value) {
  __ksPrivDesc.value = value;
  return __ksReflectDefine(obj, name, __ksPrivDesc);
}
function __ksPrivGetter(obj, name, get) {
  __ksPrivGetterDesc.get = get;
  return __ksReflectDefine(obj, name, __ksPrivGetterDesc);
}
const __ksPrivWmProto = __ksObjectCreate(null);
__ksPrivProp(__ksPrivWmProto, "get", __ksWmGet);
__ksPrivProp(__ksPrivWmProto, "set", __ksWmSet);
__ksPrivProp(__ksPrivWmProto, "has", __ksWmHas);
__ksPrivProp(__ksPrivWmProto, "delete", __ksWmDelete);
const __ksPrivWsProto = __ksObjectCreate(null);
__ksPrivProp(__ksPrivWsProto, "has", __ksWsHas);
__ksPrivProp(__ksPrivWsProto, "add", __ksWsAdd);
__ksPrivProp(__ksPrivWsProto, "delete", __ksWsDelete);
const __ksPrivMapProto = __ksObjectCreate(null);
__ksPrivProp(__ksPrivMapProto, "get", __ksMapGet);
__ksPrivProp(__ksPrivMapProto, "set", __ksMapSet);
__ksPrivProp(__ksPrivMapProto, "has", __ksMapHas);
__ksPrivProp(__ksPrivMapProto, "delete", __ksMapDelete);
__ksPrivProp(__ksPrivMapProto, "clear", __ksMapClear);
__ksPrivProp(__ksPrivMapProto, "forEach", __ksMapForEach);
__ksPrivGetter(__ksPrivMapProto, "size", __ksMapSizeGet);
const __ksPrivSetProto = __ksObjectCreate(null);
__ksPrivProp(__ksPrivSetProto, "add", __ksSetAdd);
__ksPrivProp(__ksPrivSetProto, "has", __ksSetHas);
__ksPrivProp(__ksPrivSetProto, "delete", __ksSetDelete);
__ksPrivProp(__ksPrivSetProto, "clear", __ksSetClear);
__ksPrivProp(__ksPrivSetProto, "forEach", __ksSetForEach);
__ksPrivGetter(__ksPrivSetProto, "size", __ksSetSizeGet);
function __ksPrivMapNew() {
  const m = new __ksMapCtor();
  __ksReflectSetProto(m, __ksPrivMapProto);
  return m;
}
function __ksPrivSetNew() {
  const s = new __ksSetCtor();
  __ksReflectSetProto(s, __ksPrivSetProto);
  return s;
}
function __ksInstallWmMethods(map, setFn) {
  __ksPrivProp(map, "get", __ksWmGet);
  __ksPrivProp(map, "set", setFn);
  __ksPrivProp(map, "has", __ksWmHas);
  __ksPrivProp(map, "delete", __ksWmDelete);
  return map;
}
let __ksRawWasmBound = false;
let __ksShimGetId = function (handle, keyId) {
  return ks_bridge_shim_get_id(handle, keyId);
};
let __ksShimSetId = function (handle, keyId, valTag, valNum) {
  return ks_bridge_shim_set_id(handle, keyId, valTag, valNum);
};
let __ksShimSetNumId = null;
let __ksShimSetStrBufId = null;
let __ksPlanBufPtr = null;
let __ksExportFnPlan = null;
let __ksExportAccPlan = null;
let __ksRegisterBoaKey = null;
let __ksPlanBufIdxCache = -1;
let __ksPlanFnActive = false;
let __ksPlanAccActive = false;
let __ksSetIdStrId = function (handle, keyId, strId) {
  return ks_bridge_set_id_str_id(handle, keyId, strId);
};
let __ksSetIdStrBuf = function (handle, keyId, lenFlag) {
  return ks_bridge_set_id_str_buf(handle, keyId, lenFlag);
};
let __ksShimIndexSnapshot = function (handle) {
  return ks_bridge_shim_index_snapshot(handle);
};
let __ksShimIndexFlush = function (handle, kind, len) {
  return ks_bridge_shim_index_flush(handle, kind, len);
};
let __ksCallS0 = function (handle, tags, thisNum) {
  return ks_bridge_call_s0(handle, tags, thisNum);
};
let __ksCallS1 = function (handle, tags, thisNum, a0Num) {
  return ks_bridge_call_s1(handle, tags, thisNum, a0Num);
};
let __ksCallS2 = function (handle, tags, thisNum, a0Num, a1Num) {
  return ks_bridge_call_s2(handle, tags, thisNum, a0Num, a1Num);
};
let __ksCallS3 = function (handle, tags, thisNum, a0Num, a1Num, a2Num) {
  return ks_bridge_call_s3(handle, tags, thisNum, a0Num, a1Num, a2Num);
};
let __ksCallS4 = function (handle, tags, thisNum, a0, a1, a2, a3) {
  return ks_bridge_call_s4(handle, tags, thisNum, a0, a1, a2, a3);
};
let __ksCallS5 = function (handle, tags, thisNum, a0, a1, a2, a3, a4) {
  return ks_bridge_call_s5(handle, tags, thisNum, a0, a1, a2, a3, a4);
};
let __ksConstructS0 = function (handle) {
  return ks_bridge_construct_s0(handle);
};
let __ksConstructS1 = function (handle, tags, a0) {
  return ks_bridge_construct_s1(handle, tags, a0);
};
let __ksConstructS2 = function (handle, tags, a0, a1) {
  return ks_bridge_construct_s2(handle, tags, a0, a1);
};
let __ksConstructS3 = function (handle, tags, a0, a1, a2) {
  return ks_bridge_construct_s3(handle, tags, a0, a1, a2);
};
let __ksMethodS0 = function (fnHandle, recvHandle, thisTag, thisNum) {
  return ks_bridge_method_s0(fnHandle, recvHandle, thisTag, thisNum);
};
let __ksMethodS1 = function (fnHandle, recvHandle, tags, thisNum, a0Num) {
  return ks_bridge_method_s1(fnHandle, recvHandle, tags, thisNum, a0Num);
};
let __ksMethodS2 = function (fnHandle, recvHandle, tags, thisNum, a0Num, a1Num) {
  return ks_bridge_method_s2(fnHandle, recvHandle, tags, thisNum, a0Num, a1Num);
};
let __ksMethodS3 = function (fnHandle, recvHandle, tags, thisNum, a0Num, a1Num, a2Num) {
  return ks_bridge_method_s3(fnHandle, recvHandle, tags, thisNum, a0Num, a1Num, a2Num);
};
function __ksBindRawWasm() {
  if (__ksRawWasmBound) return;
  __ksRawWasmBound = true;
  const w = wasm;
  __ksPlanBufPtr = typeof w.ks_bridge_plan_buf_ptr === "function" ? w.ks_bridge_plan_buf_ptr : null;
  __ksExportFnPlan =
    typeof w.ks_bridge_export_fn_plan === "function" ? w.ks_bridge_export_fn_plan : null;
  __ksExportAccPlan =
    typeof w.ks_bridge_export_acc_plan === "function" ? w.ks_bridge_export_acc_plan : null;
  __ksRegisterBoaKey =
    typeof w.ks_bridge_register_boa_key === "function" ? w.ks_bridge_register_boa_key : null;
  __ksExportCtorPlan =
    typeof w.ks_bridge_export_ctor_plan === "function" ? w.ks_bridge_export_ctor_plan : null;
  __ksMaterializeCtor =
    typeof w.ks_bridge_materialize_ctor === "function" ? w.ks_bridge_materialize_ctor : null;
  __ksPlanBufIdxCache = -1;
  __ksPlanFnActive = __ksPlanBufPtr !== null && __ksExportFnPlan !== null;
  __ksPlanAccActive = __ksPlanBufPtr !== null && __ksExportAccPlan !== null;
  __ksPlanCtorActive =
    __ksPlanBufPtr !== null && __ksExportCtorPlan !== null && __ksMaterializeCtor !== null;
  if (typeof w.ks_bridge_shim_get_id !== "function") return;
  __ksShimGetId = w.ks_bridge_shim_get_id;
  __ksShimSetId = w.ks_bridge_shim_set_id;
  __ksShimSetNumId =
    typeof w.ks_bridge_shim_set_num_id === "function" ? w.ks_bridge_shim_set_num_id : null;
  __ksShimSetStrBufId =
    typeof w.ks_bridge_shim_set_str_buf_id === "function"
      ? w.ks_bridge_shim_set_str_buf_id
      : null;
  __ksSetIdStrId = w.ks_bridge_set_id_str_id;
  __ksSetIdStrBuf = w.ks_bridge_set_id_str_buf;
  if (typeof w.ks_bridge_shim_index_snapshot === "function") {
    __ksShimIndexSnapshot = w.ks_bridge_shim_index_snapshot;
    __ksShimIndexFlush = w.ks_bridge_shim_index_flush;
  }
  __ksCallS0 = w.ks_bridge_call_s0;
  __ksCallS1 = w.ks_bridge_call_s1;
  __ksCallS2 = w.ks_bridge_call_s2;
  __ksCallS3 = w.ks_bridge_call_s3;
  __ksCallS4 = w.ks_bridge_call_s4;
  __ksCallS5 = w.ks_bridge_call_s5;
  __ksConstructS0 = w.ks_bridge_construct_s0;
  __ksConstructS1 = w.ks_bridge_construct_s1;
  __ksConstructS2 = w.ks_bridge_construct_s2;
  __ksConstructS3 = w.ks_bridge_construct_s3;
  __ksMethodS0 = w.ks_bridge_method_s0;
  __ksMethodS1 = w.ks_bridge_method_s1;
  __ksMethodS2 = w.ks_bridge_method_s2;
  __ksMethodS3 = w.ks_bridge_method_s3;
}
const __ksChainUnsafe = new WeakSet();
__ksReflectSetProto(__ksChainUnsafe, __ksPrivWsProto);
const __ksTargetHandles = new WeakMap();
const __ksOurV8 = new WeakMap();
const __ksV8BoaCache = new WeakMap();
const __ksV8FnHandles = new WeakMap();
const __ksMarkChainUnsafe = function (key) {
  if (key !== null && (typeof key === "object" || typeof key === "function")) {
    __ksChainUnsafe.add(key);
  }
};
// Bridge maps keep WeakMap identity for instanceof checks; own methods shadow the prototype.
__ksInstallWmMethods(__ksTargetHandles, function (key, value) {
  __ksDirectCall(__ksWmSet, __ksTargetHandles, key, value);
  __ksMarkChainUnsafe(key);
  return this;
});
__ksInstallWmMethods(__ksOurV8, function (key, value) {
  __ksDirectCall(__ksWmSet, __ksOurV8, key, value);
  __ksMarkChainUnsafe(key);
  return this;
});
__ksInstallWmMethods(__ksV8BoaCache, __ksWmSet);
__ksInstallWmMethods(__ksV8FnHandles, __ksWmSet);
let __ksIntrinsicProtos = null;
const __ksPromiseCtor = typeof Promise === "function" ? Promise : null;
const __ksPromiseProto = __ksPromiseCtor !== null ? __ksPromiseCtor.prototype : null;
const __ksSymbolCtor = Symbol;
const __ksSymbolHasInstance = __ksSymbolCtor.hasInstance;
const __ksShellLease = __ksSymbolCtor("ksLease");
const __ksShellSelf = __ksSymbolCtor("ksSelf");
const __ksLazyPeekSym = __ksSymbolCtor();
const __ksFnProto = Function.prototype;
const __ksFnHasInstance = __ksFnProto[__ksSymbolHasInstance];
const __ksFnToString = __ksFnProto.toString;
const __ksStringProto = String.prototype;
const __ksOrigStrSlice = __ksStringProto.slice;
const __ksOrigString = String;
const __ksOrigTypeError = TypeError;
const __ksSymHasInstance = __ksSymbolCtor.hasInstance;
const __ksOrigHasInstance = __ksFnProto[__ksSymHasInstance];
const __ksV8FnPlanId = new WeakMap();
const __ksV8FnPlanBySrc = __ksPrivMapNew();
const __ksV8ProtoMethodHint = new __ksWeakMapCtor();
const __ksV8PureCtor = new __ksWeakMapCtor();
let __ksPureProto = null;
let __ksPureKeys = null;
let __ksPureImmutableProto = false;
let __ksPureCtorSlot = 0;
let __ksPureCtorEpoch = 0;
let __ksPureCtorKeys = null;
let __ksPureCtorKeyIds = null;
let __ksPureCtorHintKeyId = 0;
let __ksPureCtorHintPlanId = 0;
let __ksPureCtorProbeFirst = 0;
let __ksV8PlanSeq = 0;
const __ksV8PlanBrandById = [];
__ksReflectSetProto(__ksV8PlanBrandById, null);
const __ksBrandPairOk = new __ksWeakMapCtor();
function __ks_bridge_set_intrinsic_protos(protos) {
  __ksIntrinsicProtos = protos;
  if (protos !== null && typeof protos === "object") {
    __ksReflectSetProto(protos, __ksPrivWmProto);
  }
}
function __ks_bridge_maps() {
  return [__ksTargetHandles, __ksOurV8, __ksV8BoaCache, __ksV8FnHandles];
}
function __ks_bridge_chain_unsafe() {
  return __ksChainUnsafe;
}
const __ksV8Mirror = [];
__ksReflectSetProto(__ksV8Mirror, null);
const __ksV8MirrorGen = __ksObjectCreate(null);
const __ksV8PropHints = __ksPrivMapNew();
const __ksV8ProtoObjs = new WeakSet();
__ksReflectSetProto(__ksV8ProtoObjs, __ksPrivWsProto);
const __ksV8MirrorSlots = new WeakMap();
__ksReflectSetProto(__ksV8MirrorSlots, __ksPrivWmProto);
function __ksV8MirrorGenBump(slot) {
  let gen = ((__ksV8MirrorGen[slot] | 0) + 1) | 0;
  if (gen <= 0 || gen >= 0x1000000) gen = 1;
  __ksV8MirrorGen[slot] = gen;
}
function __ksHintGet(slot, keyId) {
  if (keyId === 0 || __ksV8PropHints.size === 0) return undefined;
  const hit = __ksV8PropHints.get((slot >>> 0) * 4294967296 + keyId);
  if (hit === undefined) return undefined;
  const gen = __ksV8MirrorGen[slot];
  if (gen === undefined || (hit & 0xffffff) !== (gen & 0xffffff)) return undefined;
  return hit >>> 24;
}
function __ksHintSet(slot, keyId, flags) {
  if (keyId === 0) return;
  const s = slot >>> 0;
  let gen = __ksV8MirrorGen[s];
  if (gen === undefined) {
    gen = 1;
    __ksV8MirrorGen[s] = 1;
  }
  if (__ksV8PropHints.size >= 4096) __ksV8PropHints.clear();
  __ksV8PropHints.set(
    s * 4294967296 + keyId,
    (((flags & 0xff) << 24) | (gen & 0xffffff)) >>> 0,
  );
}
function __ksHintClear(slot, keyId) {
  if (keyId === 0 || __ksV8PropHints.size === 0) return;
  __ksV8PropHints.delete((slot >>> 0) * 4294967296 + keyId);
}
function __ks_v8_hint_reset() {
  __ksV8PropHints.clear();
}
function __ks_v8_mirror_set(slot, v) {
  slot = slot >>> 0;
  if (slot === __ksPureCtorSlot) __ksPureCtorEpoch = 0;
  __ksV8MirrorGenBump(slot);
  __ksV8Mirror[slot] = v;
  if (v === null || (typeof v !== "object" && typeof v !== "function")) return false;
  __ksV8MirrorSlots.set(v, slot);
  return __ksV8ProtoObjs.has(v);
}
function __ks_v8_mirror_del(slot) {
  if ((slot >>> 0) === __ksPureCtorSlot) __ksPureCtorEpoch = 0;
  __ks_v8_mirror_set(slot, undefined);
}
function __ks_v8_mirror_clear() {
  __ksV8Mirror.length = 0;
  __ksV8PropHints.clear();
  __ksPureCtorEpoch = 0;
}
const __ksBoaKeys = [undefined];
__ksReflectSetProto(__ksBoaKeys, null);
const __ksBoaKeyIds = __ksPrivMapNew();
function __ks_v8_key_set(id, key) {
  if (__ksPureCtorEpoch !== 0) __ksPureCtorEpoch = 0;
  __ksBoaKeys[id] = key;
  if (typeof key === "string") {
    __ksBoaKeyIds.set(key, id);
  }
}
const __ksIdToStr = [undefined];
__ksReflectSetProto(__ksIdToStr, null);
const __ksStrToId = __ksPrivMapNew();
const __ksStrMax = 1024;
let __ksV8StrNext = 513;
let __ksLastStr = undefined;
let __ksLastStrId = 0;
const __ksStrSeen = [];
__ksReflectSetProto(__ksStrSeen, null);
for (let __ksSeenI = 0; __ksSeenI < 256; __ksSeenI++) __ksStrSeen[__ksSeenI] = undefined;
const __ksStrCharCodeAt = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksCharCodeAt]);
function __ks_v8_str_set(id, str) {
  if (id < 1 || id > __ksStrMax) return;
  __ksIdToStr[id] = str;
  __ksStrToId.set(str, id);
}
function __ks_v8_str_get(id) {
  if (id < 1 || id > __ksStrMax) return undefined;
  return __ksIdToStr[id];
}
// Direct-mapped two-hit filter of primitive strings (never objects): one-shot values
// stay out of the intern tables and repeated values intern on their second sight.
function __ksMaybeAutoInternV8Str(v) {
  if (typeof v !== "string" || v.length === 0 || v.length > 256 || __ksV8StrNext > __ksStrMax) {
    return 0;
  }
  const len = v.length;
  let hash = len * 131 + __ksStrCharCodeAt(v, 0) * 17 + __ksStrCharCodeAt(v, len - 1) * 29;
  if (len > 8) hash += __ksStrCharCodeAt(v, len >>> 1) * 7;
  const slot = hash & 255;
  if (__ksStrSeen[slot] === v) {
    const id = __ksV8StrNext++;
    __ks_v8_str_set(id, v);
    return id;
  }
  __ksStrSeen[slot] = v;
  return 0;
}
let __ksRetMetaIdx = -1;
let __ksEpochU32 = null;
let __ksEpochOff = 0;
function __ksRefreshEpochView() {
  let idx = __ksRetMetaIdx;
  if (idx < 0) idx = __ksMetaIdx();
  const mem = getUint32ArrayMemory0();
  __ksEpochU32 = mem;
  __ksEpochOff = idx + 6;
  return mem;
}
function __ksMetaIdx() {
  let idx = __ksRetMetaIdx;
  if (idx < 0) {
    idx = wasm.ks_bridge_ret_meta_ptr() >>> 2;
    __ksRetMetaIdx = idx;
    __ksEpochOff = idx + 6;
    __ksEpochU32 = getUint32ArrayMemory0();
  }
  return idx;
}
function __ksWriteHostMeta(tag, handle) {
  const idx = __ksMetaIdx();
  const mem = getUint32ArrayMemory0();
  const lo = handle >>> 0;
  const hi = handle === lo ? 0 : (handle - lo) / 4294967296;
  mem[idx] = (hi << 4) | tag;
  mem[idx + 1] = lo;
}
let __ksStrBufPtr = -1;
let __ksStrBufBuffer = null;
let __ksStrBufMem = null;
let __ksStrBufU8 = null;
let __ksStrBufU16 = null;
let __ksStrEnc0 = null;
let __ksStrEnc2048 = null;
const __ksStrViewKeys = [];
const __ksStrViews = [];
for (let __ksViewI = 0; __ksViewI < 8; __ksViewI++) {
  __ksStrViewKeys[__ksViewI] = -1;
  __ksStrViews[__ksViewI] = null;
}
const __ksStrCodes = [];
function __ksRefreshStrBuf() {
  if (typeof wasm.ks_bridge_str_buf_ptr !== "function") return false;
  if (__ksStrBufPtr < 0) __ksStrBufPtr = wasm.ks_bridge_str_buf_ptr() >>> 0;
  const mem = getUint8ArrayMemory0();
  if (mem === __ksStrBufMem) return true;
  const buffer = __ksDirectCall(__ksTaBufferGet, mem);
  if (buffer !== __ksStrBufBuffer) {
    const avail = buffer.byteLength - __ksStrBufPtr;
    if (avail <= 0) return false;
    const cap = avail < 4096 ? avail : 4096;
    __ksStrBufBuffer = buffer;
    __ksStrBufU8 = new __ksU8ArrayCtor(buffer, __ksStrBufPtr, cap);
    __ksStrBufU16 =
      (__ksStrBufPtr & 1) === 0 ? new __ksU16ArrayCtor(buffer, __ksStrBufPtr, cap >>> 1) : null;
    __ksStrEnc0 = new __ksU8ArrayCtor(buffer, __ksStrBufPtr, cap < 2048 ? cap : 2048);
    __ksStrEnc2048 =
      cap > 2048 ? new __ksU8ArrayCtor(buffer, __ksStrBufPtr + 2048, cap - 2048) : null;
    for (let i = 0; i < 8; i++) {
      __ksStrViewKeys[i] = -1;
      __ksStrViews[i] = null;
    }
  }
  __ksStrBufMem = mem;
  return true;
}
function __ksStringBytes(len, offset) {
  if (!__ksRefreshStrBuf()) return null;
  const key = (offset << 16) | len;
  const slot = ((offset >>> 2) + len) & 7;
  if (__ksStrViewKeys[slot] === key && __ksStrViews[slot] !== null) return __ksStrViews[slot];
  const view = new __ksU8ArrayCtor(__ksStrBufBuffer, __ksStrBufPtr + offset, len);
  __ksStrViewKeys[slot] = key;
  __ksStrViews[slot] = view;
  return view;
}
function __ksDecodeAscii(offset, len) {
  if (len === 0) return "";
  if (!__ksRefreshStrBuf()) return "";
  const u8 = __ksStrBufU8;
  switch (len) {
    case 1:
      return __ksFromCharCode(u8[offset]);
    case 2:
      return __ksFromCharCode(u8[offset], u8[offset + 1]);
    case 3:
      return __ksFromCharCode(u8[offset], u8[offset + 1], u8[offset + 2]);
    case 4:
      return __ksFromCharCode(u8[offset], u8[offset + 1], u8[offset + 2], u8[offset + 3]);
    case 5:
      return __ksFromCharCode(
        u8[offset],
        u8[offset + 1],
        u8[offset + 2],
        u8[offset + 3],
        u8[offset + 4],
      );
    case 6:
      return __ksFromCharCode(
        u8[offset],
        u8[offset + 1],
        u8[offset + 2],
        u8[offset + 3],
        u8[offset + 4],
        u8[offset + 5],
      );
    case 7:
      return __ksFromCharCode(
        u8[offset],
        u8[offset + 1],
        u8[offset + 2],
        u8[offset + 3],
        u8[offset + 4],
        u8[offset + 5],
        u8[offset + 6],
      );
    case 8:
      return __ksFromCharCode(
        u8[offset],
        u8[offset + 1],
        u8[offset + 2],
        u8[offset + 3],
        u8[offset + 4],
        u8[offset + 5],
        u8[offset + 6],
        u8[offset + 7],
      );
  }
  if (len <= 512) {
    const codes = __ksStrCodes;
    for (let i = 0; i < len; i++) codes[i] = u8[offset + i];
    codes.length = len;
    return __ksBridgeApply(__ksFromCharCode, undefined, codes);
  }
  if (__ksDecode) {
    const bytes = __ksStringBytes(len, offset);
    if (bytes !== null) return __ksDirectCall(__ksDecode, __ksUtf8Decoder, bytes);
  }
  const codes = __ksStrCodes;
  for (let i = 0; i < len; i++) codes[i] = u8[offset + i];
  codes.length = len;
  return __ksBridgeApply(__ksFromCharCode, undefined, codes);
}
function __ksDecodeUtf16(offset, len, allowDecoder) {
  if (len === 0) return "";
  if (!__ksRefreshStrBuf()) return "";
  const units = __ksStrBufU16;
  const base = offset >>> 1;
  const direct =
    len <= 512 || !allowDecoder || __ksDecode === null || __ksUtf16Decoder === null;
  if (units !== null && direct) {
    switch (len) {
      case 1:
        return __ksFromCharCode(units[base]);
      case 2:
        return __ksFromCharCode(units[base], units[base + 1]);
      case 3:
        return __ksFromCharCode(units[base], units[base + 1], units[base + 2]);
      case 4:
        return __ksFromCharCode(
          units[base],
          units[base + 1],
          units[base + 2],
          units[base + 3],
        );
    }
    const codes = __ksStrCodes;
    for (let i = 0; i < len; i++) codes[i] = units[base + i];
    codes.length = len;
    return __ksBridgeApply(__ksFromCharCode, undefined, codes);
  }
  if (allowDecoder && __ksDecode && __ksUtf16Decoder) {
    const bytes = __ksStringBytes(len * 2, offset);
    if (bytes !== null) return __ksDirectCall(__ksDecode, __ksUtf16Decoder, bytes);
  }
  const u8 = __ksStrBufU8;
  const codes = __ksStrCodes;
  const byteBase = offset;
  for (let i = 0; i < len; i++) {
    codes[i] = u8[byteBase + i * 2] | (u8[byteBase + i * 2 + 1] << 8);
  }
  codes.length = len;
  return __ksBridgeApply(__ksFromCharCode, undefined, codes);
}
function __ksEncodeAscii(s, offset) {
  const len = s.length;
  if (len === 0 || len > 2048) return 0;
  if (len <= 512) {
    if (len > 16 &&
        (__ksStrCharCodeAt(s, 0) > 127 || __ksStrCharCodeAt(s, len - 1) > 127)) {
      return 0;
    }
    if (!__ksRefreshStrBuf()) return 0;
    const u8 = __ksStrBufU8;
    for (let i = 0; i < len; i++) {
      const c = __ksStrCharCodeAt(s, i);
      if (c > 127) return 0;
      u8[offset + i] = c;
    }
    return len;
  }
  // Wide strings make encodeInto fail; check the ends before paying for a view scan.
  if (__ksStrCharCodeAt(s, 0) > 127 || __ksStrCharCodeAt(s, len - 1) > 127) return 0;
  if (!__ksEncodeInto) return 0;
  if (!__ksRefreshStrBuf()) return 0;
  const view = offset === 0 ? __ksStrEnc0 : offset === 2048 ? __ksStrEnc2048 : null;
  if (view === null) return 0;
  const result = __ksDirectCall(__ksEncodeInto, __ksTextEncoder, s, view);
  return result.read === len && result.written === len ? result.written : 0;
}
function __ksEncodeString(s) {
  const slen = s.length;
  const flag = __ksEncodeAscii(s, 2048);
  if (flag !== 0) return flag;
  if (slen > 1024) return 0;
  if (!__ksRefreshStrBuf() || __ksStrBufU16 === null) return 0;
  const units = __ksStrBufU16;
  for (let i = 0; i < slen; i++) {
    units[1024 + i] = __ksStrCharCodeAt(s, i);
  }
  return 0x8000 | slen;
}
function __ks_str_to_ascii_buf(s) {
  return __ksEncodeAscii(s, 2048);
}
function __ks_str_from_ascii_buf(len) {
  return __ksDecodeAscii(2048, len);
}
function __ks_str_from_buf(tag, len) {
  return __ksCallScalarVal(tag >>> 0, len >>> 0);
}
function __ks_str_to_buf(s) {
  return __ksEncodeString(s);
}
const __ksWeakRefCtor = typeof WeakRef === "function" ? WeakRef : null;
const __ksWeakRefDeref = __ksWeakRefCtor ? WeakRef.prototype.deref : null;
// Keep WeakRefs on V8's canonical prototype: custom protos force dictionary mode.
function __ksNewWeakRef(v) {
  return new __ksWeakRefCtor(v);
}
const __ksBoaSlotRefArr = [];
const __ksBoaSlotGenArr = [];
__ksReflectSetProto(__ksBoaSlotRefArr, null);
__ksReflectSetProto(__ksBoaSlotGenArr, null);
const __ksBoaSlotClear = function (slot) {
  const idx = slot >>> 0;
  const had = __ksBoaSlotRefArr[idx] !== undefined || __ksBoaSlotGenArr[idx] !== undefined;
  __ksBoaSlotRefArr[idx] = undefined;
  __ksBoaSlotGenArr[idx] = undefined;
  return had;
};
__ksBoaSlotRefArr.delete = function (slot) {
  return __ksBoaSlotClear(slot);
};
__ksBoaSlotGenArr.delete = function (slot) {
  return __ksBoaSlotClear(slot);
};
__ksBoaSlotRefArr.get = function (slot) {
  return __ksBoaSlotRefArr[slot >>> 0];
};
__ksBoaSlotGenArr.get = function (slot) {
  return __ksBoaSlotGenArr[slot >>> 0];
};
__ksBoaSlotRefArr.set = function (slot, ref) {
  __ksBoaSlotRefArr[slot >>> 0] = ref;
  return __ksBoaSlotRefArr;
};
__ksBoaSlotGenArr.set = function (slot, gen) {
  __ksBoaSlotGenArr[slot >>> 0] = gen;
  return __ksBoaSlotGenArr;
};
const __ksBoaSlotRefs = __ksBoaSlotRefArr;
const __ksBoaSlotGens = __ksBoaSlotGenArr;
function __ks_v8_boa_slot_set(slot, v) {
  if (
    __ksWeakRefCtor === null ||
    v === null ||
    (typeof v !== "object" && typeof v !== "function")
  ) {
    return undefined;
  }
  const idx = slot >>> 0;
  const hi = slot === idx ? 0 : (slot - idx) / 4294967296;
  __ksBoaSlotGenArr[idx] = hi;
  const ref = __ksNewWeakRef(v);
  __ksBoaSlotRefArr[idx] = ref;
  return ref;
}
function __ksBoaSlotTake(w0, lo) {
  const idx = lo >>> 0;
  const gen = w0 >>> 4;
  if (__ksBoaSlotGenArr[idx] !== gen) {
    return ks_bridge_take_ret();
  }
  const ref = __ksBoaSlotRefArr[idx];
  if (ref === undefined) return ks_bridge_take_ret();
  const v = __ksDirectCall(__ksWeakRefDeref, ref);
  return v === undefined ? ks_bridge_take_ret() : v;
}
const __ksBoaLeaseMaxHandles = 512;
const __ksBoaLeaseMaxKeys = 64;
const __ksBoaLease = __ksPrivMapNew();
const __ksDirtyLeases = __ksPrivSetNew();
const __ksPlanBail = __ksObjectCreate(null);
const __ksJsPlans = __ksPrivMapNew();
const __ksJsCtorPlans = __ksPrivMapNew();
let __ksCtorPlanGen = 1;
let __ksExportCtorPlan = null;
let __ksMaterializeCtor = null;
let __ksPlanCtorActive = false;
let __ksLazyHandleSeq = 0;
let __ksLazyLive = 0;
const __ksPlanRegs = new Array(16);
for (let __ksPlanInitI = 0; __ksPlanInitI < 16; __ksPlanInitI++) {
  __ksPlanRegs[__ksPlanInitI] = undefined;
}
const __ksPlanTag = new __ksU8ArrayCtor(16);
const __ksPlanNums = new __ksF64ArrayCtor(16);
const __ksPlanWHandle = [0, 0, 0, 0];
const __ksPlanWKey = [0, 0, 0, 0];
const __ksPlanWVal = [0, 0, 0, 0];
const __ksPlanStrCodes = [];
const __ksPlanStrCodesCap = 76;
let __ksDirtyLeaseCount = 0;
let __ksBoaLeaseLive = false;
let __ksBoaLeaseInherited = false;
let __ksProtoMethodLeaseCount = 0;
const __ksLeaseMruHandles = [-1, -1, -1, -1];
const __ksLeaseMruLeases = [null, null, null, null];
let __ksLeaseMruNext = 0;
let __ksLeaseMapGen = 1;
const __ksShellLeaseDesc = __ksObjectCreate(null);
__ksShellLeaseDesc.value = undefined;
__ksShellLeaseDesc.writable = true;
__ksShellLeaseDesc.enumerable = false;
__ksShellLeaseDesc.configurable = true;
const __ksShellSelfDesc = __ksObjectCreate(null);
__ksShellSelfDesc.value = undefined;
__ksShellSelfDesc.writable = true;
__ksShellSelfDesc.enumerable = false;
__ksShellSelfDesc.configurable = true;
let __ksProtoMethodWrappers = null;
function __ksLeaseMruInsert(handle, lease) {
  __ksLeaseMruHandles[__ksLeaseMruNext] = handle;
  __ksLeaseMruLeases[__ksLeaseMruNext] = lease;
  __ksLeaseMruNext = (__ksLeaseMruNext + 1) & 3;
}
function __ksClearBoaLeases() {
  __ksBoaLease.clear();
  __ksJsPlans.clear();
  __ksJsCtorPlans.clear();
  __ksCtorPlanGen = (__ksCtorPlanGen + 1) | 0;
  if (__ksProtoMethodWrappers !== null) __ksProtoMethodWrappers.clear();
  __ksBoaLeaseInherited = false;
  __ksProtoMethodLeaseCount = 0;
  __ksLeaseMapGen = (__ksLeaseMapGen + 1) | 0;
  if (__ksLeaseMapGen === 0) __ksLeaseMapGen = 1;
  for (let i = 0; i < 4; i++) {
    __ksLeaseMruHandles[i] = -1;
    __ksLeaseMruLeases[i] = null;
  }
  __ksLeaseMruNext = 0;
}
function __ksLeaseForHandle(handle) {
  if (handle === __ksLeaseMruHandles[0]) return __ksLeaseMruLeases[0];
  if (handle === __ksLeaseMruHandles[1]) return __ksLeaseMruLeases[1];
  if (handle === __ksLeaseMruHandles[2]) return __ksLeaseMruLeases[2];
  if (handle === __ksLeaseMruHandles[3]) return __ksLeaseMruLeases[3];
  const lease = __ksBoaLease.get(handle);
  if (lease !== undefined) __ksLeaseMruInsert(handle, lease);
  return lease;
}
function __ksAttachShellLease(shell, handle, proxy) {
  let lease = __ksLeaseForHandle(handle);
  if (lease === undefined) lease = __ksLeaseEnsure(handle);
  if (lease === undefined || lease === null) return null;
  if (lease.handle !== handle) lease.handle = handle;
  lease.gen = __ksLeaseMapGen;
  __ksShellLeaseDesc.value = lease;
  __ksReflectDefine(shell, __ksShellLease, __ksShellLeaseDesc);
  __ksShellLeaseDesc.value = undefined;
  if (proxy !== undefined && proxy !== null) {
    __ksShellSelfDesc.value = proxy;
    __ksReflectDefine(shell, __ksShellSelf, __ksShellSelfDesc);
    __ksShellSelfDesc.value = undefined;
  }
  return lease;
}
function __ksLeaseEpochNow() {
  if (__ksEpochU32 !== null) {
    const e = __ksEpochU32[__ksEpochOff];
    if (e !== undefined) return e;
  }
  return __ksRefreshEpochView()[__ksEpochOff];
}
function __ksClearLeaseDirtyWord() {
  const meta = __ksMetaIdx();
  const mem = getUint32ArrayMemory0();
  mem[meta + 5] &= ~1;
}
function __ksBumpBoaLeaseEpoch() {
  const idx = __ksMetaIdx();
  let mem = getUint32ArrayMemory0();
  let next = (mem[idx + 6] + 1) | 0;
  if (next === 0) {
    if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
    __ksClearBoaLeases();
    next = 1;
    mem = getUint32ArrayMemory0();
  }
  mem[idx + 6] = next;
  __ksBoaLeaseInherited = false;
}
function __ksLeaseProxy(slot) {
  if (__ksWeakRefDeref === null) return undefined;
  const idx = slot >>> 0;
  const hi = slot === idx ? 0 : (slot - idx) / 4294967296;
  if (__ksBoaSlotGenArr[idx] !== hi) return undefined;
  const ref = __ksBoaSlotRefArr[idx];

  if (ref === undefined) return undefined;
  const v = __ksDirectCall(__ksWeakRefDeref, ref);
  return v === undefined ? undefined : v;
}
function __ks_v8_boa_slot_deref(slot) {
  return __ksLeaseProxy(slot);
}
function __ksLeaseMaps(lease) {
  if (lease.flags === null) {
    lease.vals = __ksObjectCreate(null);
    lease.flags = __ksObjectCreate(null);
    lease.used = [];
    lease.usedFlags = lease.flags;
    lease.valsByKey = null;
    lease.descsByKey = null;
    lease.phOnly = false;
  }
}
function __ksLeaseReset(lease, epoch) {
  const flags = lease.flags;
  const used = lease.used;
  if (flags !== null) {
    const vals = lease.vals;
    if (
      used !== null &&
      lease.usedFlags === flags &&
      used.length === lease.count &&
      used.length <= 32
    ) {
      for (let i = 0; i < used.length; i++) {
        const k = used[i];
        __ksReflectDelete(flags, k);
        if (vals !== null) __ksReflectDelete(vals, k);
      }
      used.length = 0;
    } else {
      lease.flags = null;
      lease.vals = null;
      lease.used = null;
      lease.usedFlags = null;
    }
  } else {
    if (used !== null) used.length = 0;
    lease.vals = null;
    lease.used = null;
    lease.usedFlags = null;
  }
  lease.epoch = epoch;
  lease.dirty = null;
  lease.queued = false;
  lease.keys = null;
  lease.proto = undefined;
  lease.protoSet = false;
  lease.protoIsObj = false;
  lease.count = 0;
  lease.newVals = null;
  lease.syms = null;
  lease.symCount = 0;
  lease.idxBuf = null;
  lease.idxKind = 0;
  lease.idxLen = 0;
  lease.idxDirty = false;
  lease.idxTried = false;
  lease.descs = undefined;
  lease.valsByKey = null;
  lease.descsByKey = null;
  lease.phOnly = false;
  lease.accGet = null;
  lease.accSet = null;
}
function __ksLeaseEnsure(handle) {
  const epoch = __ksLeaseEpochNow();
  let lease = __ksLeaseForHandle(handle);
  if (lease !== undefined) {
    if (lease.epoch !== epoch) {
      if (lease.dirty !== null || lease.idxDirty) return null;
      __ksLeaseReset(lease, epoch);
    }
    if (lease.handle !== handle) lease.handle = handle;
    return lease;
  }
  if (__ksBoaLease.size >= __ksBoaLeaseMaxHandles) {
    if (__ksDirtyLeases.size === 0) {
      __ksClearBoaLeases();
    } else {
      return null;
    }
  }
  lease = {
    epoch: epoch,
    handle: handle,
    gen: __ksLeaseMapGen,
    vals: null,
    flags: null,
    used: null,
    usedFlags: null,
    dirty: null,
    queued: false,
    count: 0,
    keys: null,
    proto: undefined,
    protoSet: false,
    protoIsObj: false,
    newVals: null,
    syms: null,
    symCount: 0,
    idxBuf: null,
    idxKind: 0,
    idxLen: 0,
    idxDirty: false,
    idxTried: false,
    valsByKey: null,
    descsByKey: null,
    phOnly: false,
    accGet: null,
    accSet: null,
  };
  __ksBoaLease.set(handle, lease);
  __ksLeaseMruInsert(handle, lease);
  return lease;
}
function __ksMarkLeaseLive() {
  __ksBoaLeaseLive = true;
  const meta = __ksMetaIdx();
  const mem = getUint32ArrayMemory0();
  mem[meta + 5] |= 2;
}
function __ksLeaseRecord(handle, keyId, kind, val, leaseFlags) {
  const lease = __ksLeaseEnsure(handle);
  if (lease === null) return;
  lease.phOnly = false;
  lease.valsByKey = null;
  lease.descsByKey = null;
  __ksLeaseMaps(lease);
  if (lease.vals === null) lease.vals = __ksObjectCreate(null);
  if ((leaseFlags & 16) === 0) __ksBoaLeaseInherited = true;
  if (lease.flags[keyId] === undefined) {
    if (lease.count >= __ksBoaLeaseMaxKeys) return;
    lease.count += 1;
    if (lease.used !== null && lease.usedFlags === lease.flags &&
        lease.used.length < 32) {
      lease.used[lease.used.length] = keyId;
    }
  }
  const bits =
    kind |
    ((leaseFlags & 2) !== 0 ? 4 : 0) |
    ((leaseFlags & 4) !== 0 ? 8 : 0) |
    ((leaseFlags & 8) !== 0 ? 16 : 0) |
    ((leaseFlags & 16) !== 0 ? 32 : 0);
  lease.flags[keyId] = bits;
  lease.vals[keyId] = val;
  __ksMarkLeaseLive();
}
const __ksInvalidateOtherLeases = function (handle) {
  if (__ksBoaLease.size === 0) return;
  __ksBoaLease.forEach(function (lease) {
    if (lease.handle === handle) return;
    lease.phOnly = false;
    lease.newVals = null;
    lease.valsByKey = null;
    lease.descsByKey = null;
    lease.vals = null;
    lease.flags = null;
    lease.syms = null;
    lease.symCount = 0;
    lease.count = 0;
    lease.accGet = null;
    lease.accSet = null;
    if (!lease.idxDirty) {
      lease.idxBuf = null;
      lease.idxKind = 0;
      lease.idxLen = 0;
      lease.idxTried = false;
    }
    if (lease.dirty === null && !lease.idxDirty) lease.epoch = 0;
  });
};
function __ksQueueDirtyLease(lease) {
  if (lease.queued) return;
  lease.queued = true;
  lease.phOnly = false;
  __ksDirtyLeases.add(lease);
  __ksDirtyLeaseCount += 1;
  const meta = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  const mem = __ksRefreshEpochView();
  mem[meta + 5] |= 3;
}
let __ksShimIdxBufCache = -1;
function __ksShimIdxBufIdx() {
  let idx = __ksShimIdxBufCache;
  if (idx < 0) {
    idx = wasm.ks_bridge_shim_idx_ptr() >>> 2;
    __ksShimIdxBufCache = idx;
  }
  return idx;
}
function __ksIndexKey(key) {
  if (typeof key === "number") {
    return key >= 0 && key < 256 && (key | 0) === key ? key | 0 : -1;
  }
  if (typeof key !== "string") return -1;
  const idx = __ksSmallIdxObj[key];
  return idx === undefined ? -1 : idx;
}
function __ksIndexValOk(kind, val) {
  if (typeof val === "number") return true;
  if (kind === 10) return false;
  return val === null || val === undefined || typeof val === "boolean" || typeof val === "string";
}
function __ksMarkIdxTried(handle) {
  const lease = __ksLeaseEnsure(handle);
  if (lease !== null) {
    lease.idxTried = true;
    lease.phOnly = false;
  }
}
function __ksIndexLeaseArm(handle) {
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  const epoch = __ksLeaseEpochNow();
  const enc = __ksShimIndexSnapshot(handle);
  if (!(enc > 0)) {
    __ksMarkIdxTried(handle);
    return null;
  }
  if (__ksLeaseEpochNow() !== epoch) return null;
  const kind = enc & 0xff;
  const len = (enc >>> 8) & 0xffffff;
  if (kind < 1 || kind > 10 || len < 1 || len > 256) {
    __ksMarkIdxTried(handle);
    return null;
  }
  const base = __ksShimIdxBufIdx();
  const mem = getUint32ArrayMemory0();
  if (base + len * 2 > mem.length) return null;
  if (kind === 10 && __ksArrayProtoNumericSetters()) {
    const lease = __ksLeaseEnsure(handle);
    if (lease !== null) {
      lease.idxTried = true;
      lease.phOnly = false;
    }
    return null;
  }
  const f64 = __ksShimF64();
  let buf;
  if (kind === 10) {
    buf = [];
    if (f64 !== null && f64.length >= len) {
      for (let i = 0; i < len; i++) buf[i] = f64[i];
    } else {
      for (let i = 0; i < len; i++) {
        __ksF64Words[0] = mem[base + i * 2];
        __ksF64Words[1] = mem[base + i * 2 + 1];
        buf[i] = __ksF64Bits[0];
      }
    }
  } else {
    const Ctor = __ksIdxCtors[kind];
    if (Ctor === undefined) return null;
    if (f64 !== null && f64.length >= len) {
      const src =
        len === f64.length ? f64 : __ksDirectCall(__ksTaSubarray, f64, 0, len);
      buf = new Ctor(src);
    } else {
      buf = new Ctor(len);
      for (let i = 0; i < len; i++) {
        __ksF64Words[0] = mem[base + i * 2];
        __ksF64Words[1] = mem[base + i * 2 + 1];
        buf[i] = __ksF64Bits[0];
      }
    }
  }
  if (__ksLeaseEpochNow() !== epoch) return null;
  const lease = __ksLeaseEnsure(handle);
  if (lease === null || lease.epoch !== epoch) return null;
  lease.phOnly = false;
  lease.valsByKey = null;
  lease.descsByKey = null;
  lease.vals = __ksObjectCreate(null);
  lease.flags = __ksObjectCreate(null);
  lease.keys = null;
  lease.proto = undefined;
  lease.protoSet = false;
  lease.protoIsObj = false;
  lease.count = 0;
  lease.newVals = null;
  lease.idxBuf = buf;
  lease.idxKind = kind;
  lease.idxLen = len;
  lease.idxDirty = false;
  lease.idxTried = true;
  __ksMarkLeaseLive();
  return lease;
}
function __ksDropIndexLease(lease) {
  lease.phOnly = false;
  lease.valsByKey = null;
  lease.descsByKey = null;
  lease.idxBuf = null;
  lease.idxKind = 0;
  lease.idxLen = 0;
  lease.idxDirty = false;
  lease.idxTried = true;
}
function __ksFlushIndexLease(lease) {
  if (!lease.idxDirty) return;
  lease.phOnly = false;
  const kind = lease.idxKind;
  const len = lease.idxLen;
  const buf = lease.idxBuf;
  if (kind === 0 || buf === null || len === 0) {
    lease.idxDirty = false;
    return;
  }
  const base = __ksShimIdxBufIdx();
  const mem = getUint32ArrayMemory0();
  if (base + len * 2 > mem.length) {
    lease.idxDirty = false;
    return;
  }
  const f64 = __ksShimF64();
  if (f64 !== null && f64.length >= len) {
    const setFn = __ksShimF64.setFn;
    if (typeof setFn === "function") {
      __ksDirectCall(setFn, f64, buf);
    } else {
      for (let i = 0; i < len; i++) f64[i] = buf[i];
    }
  } else {
    for (let i = 0; i < len; i++) {
      __ksF64Bits[0] = buf[i];
      mem[base + i * 2] = __ksF64Words[0];
      mem[base + i * 2 + 1] = __ksF64Words[1];
    }
  }
  const r = __ksShimIndexFlush(lease.handle, kind, len);
  if (r === 1) {
    lease.idxDirty = false;
    return;
  }
  if (r === 2) throw ks_bridge_take_ret();
  for (let i = 0; i < len; i++) {
    const key = "" + i;
    const raw = __ksInternKey(key);
    const keyId = raw & 0x7fffffff;
    if (keyId === 0) continue;
    const val = buf[i];
    if ((raw & 0x80000000) !== 0) {
      ks_bridge_shim_set(lease.handle, keyId, 4 | (4 << 4), val, undefined, key, undefined, undefined);
    } else {
      const rr = __ksShimSetId(lease.handle, keyId, 4, val);
      if (rr === 2) throw ks_bridge_take_ret();
    }
  }
  lease.idxDirty = false;
}
function __ksFlushOneDirty(lease) {
  lease.phOnly = false;
  const dirty = lease.dirty;
  if (dirty !== null) {
    const handle = lease.handle;
    for (const keyId in dirty) {
      const val = dirty[keyId];
      if (typeof val === "string") {
        const id = __ksStrToId.get(val);
        let r;
        if (id !== undefined) {
          r = __ksSetIdStrId(handle, +keyId, id);
        } else {
          const flag = __ksEncodeString(val);
          if (flag === 0) throw new TypeError("missing bridge string buffer");
          r = __ksSetIdStrBuf(handle, +keyId, flag);
        }
        if (r === 2) throw ks_bridge_take_ret();
        continue;
      }
      let vt = 4;
      let vn = val;
      if (val === undefined) {
        vt = 0;
        vn = 0;
      } else if (val === null) {
        vt = 1;
        vn = 0;
      } else if (val === false) {
        vt = 2;
        vn = 0;
      } else if (val === true) {
        vt = 3;
        vn = 0;
      }
      const r = __ksShimSetId(handle, +keyId, vt, vn);
      if (r === 2) throw ks_bridge_take_ret();
    }
    lease.dirty = null;
  }
  if (lease.idxDirty) __ksFlushIndexLease(lease);
  lease.queued = false;
}
function __ksFlushDirtyLeases() {
  if (__ksDirtyLeaseCount === 0) return;
  __ksClearLeaseDirtyWord();
  try {
    __ksDirtyLeases.forEach(__ksFlushOneDirty);
    __ksDirtyLeases.clear();
    __ksDirtyLeaseCount = 0;
  } catch (e) {
    if (__ksDirtyLeaseCount !== 0) {
      const meta = __ksMetaIdx();
      const mem = getUint32ArrayMemory0();
      mem[meta + 5] |= 1;
    }
    throw e;
  }
}
function __ksFlushBoaLeases() {
  __ksProtoMethodLeaseCount = 0;
  if (!__ksBoaLeaseLive) return;
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  __ksBoaLeaseLive = false;
  __ksBumpBoaLeaseEpoch();
  const meta = __ksMetaIdx();
  const mem = getUint32ArrayMemory0();
  mem[meta + 5] = 0;
}
function __ks_boa_lease_flush() {
  __ksFlushBoaLeases();
}
function __ks_boa_lease_flush_dirty() {
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
}
let __ksPrehydrateIdxCache = -1;
function __ksPrehydrateIdx() {
  let idx = __ksPrehydrateIdxCache;
  if (idx < 0) {
    idx = wasm.ks_bridge_prehydrate_ptr() >>> 2;
    __ksPrehydrateIdxCache = idx;
  }
  return idx;
}
const __ksPrehydrateColdBase = 40;
const __ksPrehydrateColdSlots = 4;
const __ksPrehydrateColdStride = 3;
let __ksPrehydrateColdNext = 0;
let __ksPrehydrateColdCount = 0;
let __ksPrehydratePendingHandle = 0;
let __ksPrehydratePendingRead = 0;
// Boa key id -> V8 key id, resolved once per id so prehydrate skips string hashing.
const __ksPrehydrateKeyIds = [];
function __ksPrehydrateMarkCold(lo, hi) {
  const mem = getUint32ArrayMemory0();
  const base = __ksPrehydrateIdx() + __ksPrehydrateColdBase;
  for (let i = 0; i < __ksPrehydrateColdSlots; i++) {
    const slot = base + i * __ksPrehydrateColdStride;
    if (mem[slot + 2] !== 0 && mem[slot] === lo && mem[slot + 1] === hi) return;
  }
  let pick = __ksPrehydrateColdNext & (__ksPrehydrateColdSlots - 1);
  for (let i = 0; i < __ksPrehydrateColdSlots; i++) {
    const slot = base + i * __ksPrehydrateColdStride;
    if (mem[slot + 2] === 0) {
      pick = i;
      break;
    }
  }
  const slot = base + pick * __ksPrehydrateColdStride;
  if (mem[slot + 2] === 0) {
    mem[base - 1] += 1;
    __ksPrehydrateColdCount += 1;
  }
  mem[slot] = lo;
  mem[slot + 1] = hi;
  mem[slot + 2] = 1;
  __ksPrehydrateColdNext = (pick + 1) & (__ksPrehydrateColdSlots - 1);
}
function __ksPrehydrateClearCold(lo, hi) {
  const mem = getUint32ArrayMemory0();
  const base = __ksPrehydrateIdx() + __ksPrehydrateColdBase;
  if (mem[base - 1] === 0) return;
  for (let i = 0; i < __ksPrehydrateColdSlots; i++) {
    const slot = base + i * __ksPrehydrateColdStride;
    if (mem[slot + 2] !== 0 && mem[slot] === lo && mem[slot + 1] === hi) {
      mem[slot + 2] = 0;
      mem[base - 1] -= 1;
      __ksPrehydrateColdCount =
        __ksPrehydrateColdCount > 0 ? __ksPrehydrateColdCount - 1 : 0;
      return;
    }
  }
}
function __ksPrehydrateFinalize() {
  if (__ksPrehydratePendingHandle === 0) return;
  if (__ksPrehydratePendingRead === 0) {
    const handle = __ksPrehydratePendingHandle;
    const lo = handle >>> 0;
    const hi = handle === lo ? 0 : (handle - lo) / 4294967296;
    __ksPrehydrateMarkCold(lo, hi);
  }
  __ksPrehydratePendingHandle = 0;
  __ksPrehydratePendingRead = 0;
}
function __ksPrehydrateSlowRead(handle) {
  if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
  if (__ksPrehydrateColdCount === 0) return;
  const lo = handle >>> 0;
  const hi = handle === lo ? 0 : (handle - lo) / 4294967296;
  __ksPrehydrateClearCold(lo, hi);
}
function __ksApplyPrehydrate(phIdx) {
  let mem = getUint32ArrayMemory0();
  const count = mem[phIdx];
  mem[phIdx] = 0;
  if (count === 0 || count > 8) return;
  if (__ksPrehydratePendingHandle !== 0) {
    __ksPrehydrateFinalize();
    mem = getUint32ArrayMemory0();
  }
  const handle = mem[phIdx + 1] + mem[phIdx + 2] * 4294967296;
  const meta = __ksMetaIdx();
  const epoch = mem[meta + 6];
  let lease = __ksLeaseForHandle(handle);
  if (
    lease !== undefined &&
    lease.phOnly &&
    lease.epoch !== epoch &&
    lease.used !== null &&
    lease.used.length === count &&
    lease.flags !== null &&
    lease.vals !== null
  ) {
    const used = lease.used;
    let match = true;
    for (let i = 0; i < count; i++) {
      const boaKeyId = mem[phIdx + 4 + i * 4];
      let keyId = __ksPrehydrateKeyIds[boaKeyId];
      if (keyId === undefined) {
        const key = __ksBoaKeys[boaKeyId];
        if (key === undefined) {
          match = false;
          break;
        }
        keyId = __ksKeyIdObj[key];
        if (keyId === undefined) {
          match = false;
          break;
        }
        __ksPrehydrateKeyIds[boaKeyId] = keyId;
      }
      if (keyId !== used[i]) {
        match = false;
        break;
      }
    }
    if (match) {
      const fl = lease.flags;
      const vl = lease.vals;
      for (let i = 0; i < count; i++) {
        const base = phIdx + 4 + i * 4;
        const tagWord = mem[base + 1];
        const tag = tagWord & 15;
        let value;
        if (tag === 0) {
          value = undefined;
        } else if (tag === 1) {
          value = null;
        } else if (tag === 2) {
          value = false;
        } else if (tag === 3) {
          value = true;
        } else if (tag === 4) {
          __ksF64Words[0] = mem[base + 2];
          __ksF64Words[1] = mem[base + 3];
          value = __ksF64Bits[0];
        } else if (tag === 5) {
          value = __ksIdToStr[mem[base + 2]];
          if (value === undefined) {
            match = false;
            break;
          }
        } else if (tag === 6) {
          value = mem[base + 2] | 0;
        } else {
          match = false;
          break;
        }
        const keyId = used[i];
        fl[keyId] = 1 | ((tagWord & 16) !== 0 ? 4 : 0) | ((tagWord & 32) !== 0 ? 56 : 0);
        vl[keyId] = value;
      }
      if (match) {
        lease.epoch = epoch;
        lease.queued = false;
        lease.idxTried = false;
        lease.valsByKey = null;
        lease.descsByKey = null;
        lease.accGet = null;
        lease.accSet = null;
        __ksPrehydratePendingHandle = handle;
        __ksPrehydratePendingRead = 0;
        __ksBoaLeaseLive = true;
        mem[meta + 5] |= 2;
        return;
      }
    }
  }
  let pure = false;
  if (
    lease !== undefined &&
    lease.epoch !== epoch &&
    lease.flags !== null &&
    lease.vals !== null &&
    lease.dirty === null &&
    !lease.idxDirty &&
    lease.idxKind === 0 &&
    lease.idxBuf === null &&
    lease.idxLen === 0 &&
    lease.keys === null &&
    lease.proto === undefined &&
    !lease.protoSet &&
    lease.newVals === null &&
    lease.syms === null &&
    lease.symCount === 0 &&
    lease.descs === undefined &&
    lease.used !== null &&
    lease.usedFlags === lease.flags &&
    lease.used.length === lease.count &&
    lease.used.length <= 32
  ) {
    const used = lease.used;
    const fl = lease.flags;
    const vl = lease.vals;
    for (let u = 0; u < used.length; u++) {
      const uk = used[u];
      fl[uk] = undefined;
      vl[uk] = undefined;
    }
    used.length = 0;
    lease.count = 0;
    lease.queued = false;
    lease.idxTried = false;
    lease.valsByKey = null;
    lease.descsByKey = null;
    lease.handle = handle;
    lease.epoch = epoch;
    lease.phOnly = false;
    pure = true;
  } else if (
    lease === undefined ||
    lease.epoch !== epoch ||
    lease.flags === null ||
    lease.vals === null
  ) {
    const stale = lease === undefined || lease.epoch !== epoch;
    lease = __ksLeaseEnsure(handle);
    if (lease === null) return;
    __ksLeaseMaps(lease);
    if (stale) pure = true;
  }
  lease.accGet = null;
  lease.accSet = null;
  let applied = false;
  for (let i = 0; i < count; i++) {
    const base = phIdx + 4 + i * 4;
    const boaKeyId = mem[base];
    let keyId = __ksPrehydrateKeyIds[boaKeyId];
    if (keyId === undefined) {
      const key = __ksBoaKeys[boaKeyId];
      if (key === undefined) continue;
      const raw = __ksInternKey(key);
      keyId = raw & 0x7fffffff;
      if (keyId === 0) continue;
      if ((raw & 0x80000000) !== 0 && __ksRegisterBoaKey !== null) {
        __ksRegisterBoaKey(keyId, boaKeyId);
        mem = getUint32ArrayMemory0();
      }
      __ksPrehydrateKeyIds[boaKeyId] = keyId;
    }
    const tagWord = mem[base + 1];
    const tag = tagWord & 15;
    let value;
    if (tag === 0) {
      value = undefined;
    } else if (tag === 1) {
      value = null;
    } else if (tag === 2) {
      value = false;
    } else if (tag === 3) {
      value = true;
    } else if (tag === 4) {
      __ksF64Words[0] = mem[base + 2];
      __ksF64Words[1] = mem[base + 3];
      value = __ksF64Bits[0];
    } else if (tag === 5) {
      value = __ksIdToStr[mem[base + 2]];
      if (value === undefined) continue;
    } else if (tag === 6) {
      value = mem[base + 2] | 0;
    } else {
      continue;
    }
    if (lease.flags[keyId] === undefined) {
      if (lease.count >= __ksBoaLeaseMaxKeys) continue;
      lease.count += 1;
      if (lease.used !== null && lease.usedFlags === lease.flags &&
          lease.used.length < 32) {
        lease.used[lease.used.length] = keyId;
      }
    }
    lease.flags[keyId] = 1 | ((tagWord & 16) !== 0 ? 4 : 0) | ((tagWord & 32) !== 0 ? 56 : 0);
    lease.vals[keyId] = value;
    applied = true;
  }
  if (!applied) return;
  lease.valsByKey = null;
  lease.descsByKey = null;
  if (pure) lease.phOnly = true;
  __ksPrehydratePendingHandle = handle;
  __ksPrehydratePendingRead = 0;
  __ksBoaLeaseLive = true;
  mem[meta + 5] |= 2;
}
function __ksMaybeApplyPrehydrate() {
  if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
  const phIdx = __ksPrehydrateIdx();
  if (getUint32ArrayMemory0()[phIdx] !== 0) __ksApplyPrehydrate(phIdx);
}
// Small scalar plan export buffer starts at a fixed wasm-memory word offset.
function __ksPlanBufIndex() {
  if (__ksPlanBufPtr === null) return -1;
  let base = __ksPlanBufIdxCache;
  if (base < 0) {
    base = __ksPlanBufPtr() >>> 2;
    __ksPlanBufIdxCache = base;
  }
  return base;
}
function __ksPlanEnvValid(plan, curEpoch) {
  const flags = plan.flags;
  if ((flags & 8) !== 0) {
    const pb = __ksPlanBufIndex();
    if (pb < 0 || getUint32ArrayMemory0()[pb + 171] !== 1) return false;
  }
  if ((flags & 4) !== 0) {
    if ((flags & 32) !== 0) {
      const pb = __ksPlanBufIndex();
      if (pb < 0 || (getUint32ArrayMemory0()[pb + 170] >>> 0) !== plan.planEpoch) return false;
    } else if (plan.envEpoch !== curEpoch) {
      return false;
    }
  }
  return true;
}
function __ksPlanShouldRetry(p) {
  const fl = p.flags;
  const pb = __ksPlanBufIndex();
  if (pb < 0) return false;
  const mem = getUint32ArrayMemory0();
  if ((fl & 8) !== 0 && mem[pb + 171] !== 1) return false;
  const curEpoch = __ksLeaseEpochNow();
  if ((fl & 4) !== 0) {
    if ((fl & 32) !== 0) {
      if ((mem[pb + 170] >>> 0) !== p.planEpoch) return true;
    } else if (p.envEpoch !== curEpoch) {
      return true;
    }
  }
  if ((fl & 16) !== 0 && p.envHandle !== 0) {
    const el = __ksLeaseForHandle(p.envHandle);
    if (el === undefined || el.epoch !== curEpoch || el.flags === null) return true;
    const pks = p.propKeyIds;
    for (let i = 0; i < pks.length; i++) {
      if (el.flags[pks[i]] === undefined) return true;
    }
  }
  return false;
}
// Decode BRIDGE_PLAN_BUF into a flat null-proto plan object; null means unexportable.
function __ksDecodeSmallPlan(curEpoch) {
  const base = __ksPlanBufIndex();
  if (base < 0) return null;
  let mem = getUint32ArrayMemory0();
  if (base + 172 > mem.length) return null;
  const flags = mem[base] >>> 0;
  const header = mem[base + 1] >>> 0;
  const regCount = header & 255;
  const stepCount = (header >>> 8) & 255;
  const propCount = (header >>> 16) & 255;
  const strCount = (header >>> 24) & 255;
  const constCount = mem[base + 2] >>> 0;
  const isClassCtor = (flags & 64) !== 0;
  const envPropCount = isClassCtor ? 0 : mem[base + 5] >>> 0;
  const methodCount = isClassCtor ? mem[base + 5] >>> 0 : 0;
  if (
    regCount > 16 ||
    stepCount > 32 ||
    propCount > 4 ||
    strCount > 4 ||
    constCount > 16 ||
    envPropCount > 8 ||
    methodCount > 8
  ) {
    return null;
  }
  const envOrProtoSlot = mem[base + 3] + mem[base + 4] * 4294967296;
  const envHandle = isClassCtor ? 0 : envOrProtoSlot;
  const protoSlot = isClassCtor ? envOrProtoSlot : 0;
  const consts = [];
  for (let i = 0; i < constCount; i++) consts[i] = mem[base + 6 + i] | 0;
  const propKeyIds = [];
  const propNames = [];
  for (let i = 0; i < propCount; i++) {
    const boaKeyId = mem[base + 22 + i] >>> 0;
    if (boaKeyId === 0 || !__ksHasOwnFn(__ksBoaKeys, boaKeyId)) return null;
    const name = __ksBoaKeys[boaKeyId];
    if (typeof name !== "string") return null;
    let keyId = __ksKeyIdObj[name];
    if (keyId === undefined) {
      const raw = __ksInternKey(name);
      keyId = raw & 0x7fffffff;
      if (keyId === 0) return null;
      if ((raw & 0x80000000) !== 0 && __ksRegisterBoaKey !== null) {
        __ksRegisterBoaKey(keyId, boaKeyId);
        mem = getUint32ArrayMemory0();
      }
    }
    propNames[i] = name;
    propKeyIds[i] = keyId;
  }
  const methodKeyIds = [];
  const methodFnHandles = [];
  const methodNames = [];
  if (isClassCtor) {
    for (let i = 0; i < methodCount; i++) {
      const mb = base + 58 + i * 4;
      const boaKeyId = mem[mb] >>> 0;
      const tag = mem[mb + 1] >>> 0;
      if (tag !== 7 || boaKeyId === 0 || !__ksHasOwnFn(__ksBoaKeys, boaKeyId)) return null;
      const name = __ksBoaKeys[boaKeyId];
      if (typeof name !== "string") return null;
      let keyId = __ksKeyIdObj[name];
      if (keyId === undefined) {
        const raw = __ksInternKey(name);
        keyId = raw & 0x7fffffff;
        if (keyId === 0) return null;
        if ((raw & 0x80000000) !== 0 && __ksRegisterBoaKey !== null) {
          __ksRegisterBoaKey(keyId, boaKeyId);
          mem = getUint32ArrayMemory0();
        }
      }
      const fnHandle = mem[mb + 2] + mem[mb + 3] * 4294967296;
      if (!(fnHandle > 0)) return null;
      methodNames[i] = name;
      methodKeyIds[i] = keyId;
      methodFnHandles[i] = fnHandle;
    }
  }
  const strConsts = [];
  if (strCount > 0) {
    const u8 = getUint8ArrayMemory0();
    const codes = __ksPlanStrCodes;
    for (let s = 0; s < strCount; s++) {
      const sBase = base + 90 + s * 20;
      const sLen = mem[sBase] >>> 0;
      if (sLen > __ksPlanStrCodesCap) return null;
      const off = (sBase + 1) * 4;
      if (off + sLen > u8.length) return null;
      if (sLen === 0) {
        strConsts[s] = "";
      } else {
        codes.length = sLen;
        for (let j = 0; j < sLen; j++) codes[j] = u8[off + j];
        strConsts[s] = __ksBridgeApply(__ksFromCharCode, undefined, codes);
      }
    }
  }
  const steps = new __ksI32ArrayCtor(stepCount);
  let defMask = 0;
  let defInit = true;
  let pureOps = true;
  let maxArg = -1;
  for (let i = 0; i < stepCount; i++) {
    const w = mem[base + 26 + i] | 0;
    steps[i] = w;
    const op = w & 255;
    const dst = (w >>> 8) & 255;
    const a = (w >>> 16) & 255;
    const b = (w >>> 24) & 255;
    switch (op) {
      case 0:
        if (dst >= regCount || a > 5) return null;
        break;
      case 1:
        if (dst >= regCount) return null;
        break;
      case 2:
        if (dst >= regCount || a >= constCount) return null;
        break;
      case 3:
        if (dst >= regCount) return null;
        break;
      case 4:
        if (dst >= regCount || b >= strCount) return null;
        break;
      case 5:
        if (dst >= regCount || a !== 0) return null;
        break;
      case 7:
        if (dst >= regCount || a >= regCount) return null;
        break;
      case 8:
      case 9:
        if (dst >= regCount || a >= propCount || b >= regCount) return null;
        break;
      case 10:
      case 20:
      case 21:
      case 22:
      case 23:
        if (dst >= regCount || a >= regCount) return null;
        break;
      case 11:
      case 12:
      case 13:
      case 14:
      case 15:
      case 16:
      case 17:
      case 18:
      case 19:
      case 24:
      case 25:
      case 28:
      case 29:
      case 30:
      case 31:
      case 35:
        if (dst >= regCount || a >= regCount || b >= regCount) return null;
        break;
      case 32:
        if (a > stepCount) return null;
        break;
      case 33:
      case 34:
        if (dst >= regCount || a > stepCount) return null;
        break;
      case 36:
        if (dst >= regCount || a >= propCount) return null;
        break;
      case 37:
        if (a !== 255 && a >= regCount) return null;
        break;
      default:
        return null;
    }
    let r0 = -1;
    let r1 = -1;
    let writes = false;
    if (op === 0 || op === 1 || op === 2 || op === 3 || op === 4 || op === 5 || op === 36) {
      writes = true;
    } else if (op === 7 || op === 10) {
      r0 = a;
      writes = true;
    } else if (op === 8) {
      r0 = b;
      writes = true;
    } else if (op === 9) {
      r0 = dst;
      r1 = b;
    } else if (
      (op >= 11 && op <= 19) ||
      op === 24 ||
      op === 25 ||
      (op >= 28 && op <= 31) ||
      op === 35
    ) {
      r0 = a;
      r1 = b;
      writes = true;
    } else if (op >= 20 && op <= 23) {
      r0 = a;
      writes = true;
    } else if (op === 33 || op === 34) {
      r0 = dst;
    } else if (op === 37) {
      if (a !== 255) r0 = a;
    }
    if (r0 >= 0 && (defMask & (1 << r0)) === 0) defInit = false;
    if (r1 >= 0 && (defMask & (1 << r1)) === 0) defInit = false;
    if (writes) defMask |= 1 << dst;
    if (op === 32 || op === 33 || op === 34) defInit = false;
    if (op === 0 && a > maxArg) maxArg = a;
    if (
      !(
        op === 0 ||
        op === 2 ||
        op === 7 ||
        (op >= 11 && op <= 23) ||
        (op >= 28 && op <= 31) ||
        op === 37
      )
    ) {
      pureOps = false;
    }
  }
  let pureNum = !isClassCtor && (flags & 15) === 0 && defInit && pureOps && stepCount > 0;
  let retBool = false;
  if (pureNum) {
    let boolMask = 0;
    for (let i = 0; i < stepCount; i++) {
      const w = steps[i] | 0;
      const op = w & 255;
      const dst = (w >>> 8) & 255;
      const a = (w >>> 16) & 255;
      if (op === 0 || op === 2) {
        boolMask &= ~(1 << dst);
      } else if (op === 7) {
        if ((boolMask & (1 << a)) !== 0) boolMask |= 1 << dst;
        else boolMask &= ~(1 << dst);
      } else if (op === 28 || op === 29 || op === 30 || op === 31) {
        boolMask |= 1 << dst;
      } else if (op === 37) {
        if (a !== 255 && (boolMask & (1 << a)) !== 0) retBool = true;
      } else {
        boolMask &= ~(1 << dst);
      }
    }
  }
  const plan = __ksObjectCreate(null);
  plan.flags = flags;
  plan.regCount = regCount;
  plan.stepCount = stepCount;
  plan.steps = steps;
  plan.consts = consts;
  plan.propKeyIds = propKeyIds;
  plan.propNames = propNames;
  plan.strConsts = strConsts;
  plan.envHandle = envHandle;
  plan.envEpoch = curEpoch;
  plan.planEpoch = mem[base + 170] >>> 0;
  plan.defInit = defInit;
  plan.pureNum = pureNum;
  plan.retBool = retBool;
  plan.maxArg = maxArg;
  if (isClassCtor) {
    plan.protoSlot = protoSlot;
    plan.methodKeyIds = methodKeyIds;
    plan.methodFnHandles = methodFnHandles;
    plan.methodNames = methodNames;
  }
  if ((flags & 16) !== 0 && envHandle !== 0 && envPropCount > 0) {
    const lease = __ksLeaseEnsure(envHandle);
    if (lease !== null && lease.epoch === curEpoch) {
      __ksLeaseMaps(lease);
      if (lease.vals === null) lease.vals = __ksObjectCreate(null);
      const fl = lease.flags;
      const vl = lease.vals;
      let hydrated = false;
      for (let i = 0; i < envPropCount; i++) {
        const ep = base + 58 + i * 4;
        const boaKeyId = mem[ep] >>> 0;
        if (boaKeyId === 0 || !__ksHasOwnFn(__ksBoaKeys, boaKeyId)) continue;
        const name = __ksBoaKeys[boaKeyId];
        if (typeof name !== "string") continue;
        let keyId = __ksKeyIdObj[name];
        if (keyId === undefined) {
          const raw = __ksInternKey(name);
          keyId = raw & 0x7fffffff;
          if (keyId === 0) continue;
          if ((raw & 0x80000000) !== 0 && __ksRegisterBoaKey !== null) {
            __ksRegisterBoaKey(keyId, boaKeyId);
            mem = getUint32ArrayMemory0();
          }
        }
        if (lease.dirty !== null && __ksReflectHas(lease.dirty, keyId)) continue;
        const tagWord = mem[ep + 1] >>> 0;
        const tag = tagWord & 15;
        let value;
        if (tag === 0) {
          value = undefined;
        } else if (tag === 1) {
          value = null;
        } else if (tag === 2) {
          value = false;
        } else if (tag === 3) {
          value = true;
        } else if (tag === 4) {
          __ksF64Words[0] = mem[ep + 2];
          __ksF64Words[1] = mem[ep + 3];
          value = __ksF64Bits[0];
        } else if (tag === 5) {
          const sid = mem[ep + 2] >>> 0;
          if (sid === 0 || sid >= __ksIdToStr.length || !__ksHasOwnFn(__ksIdToStr, sid)) {
            continue;
          }
          value = __ksIdToStr[sid];
        } else if (tag === 6) {
          value = mem[ep + 2] | 0;
        } else {
          continue;
        }
        if (fl[keyId] === undefined) {
          if (lease.count >= __ksBoaLeaseMaxKeys) continue;
          lease.count += 1;
          if (lease.used !== null && lease.usedFlags === lease.flags &&
              lease.used.length < 32) {
            lease.used[lease.used.length] = keyId;
          }
        }
        fl[keyId] = (tagWord & 16) !== 0 ? 5 : 1;
        vl[keyId] = value;
        hydrated = true;
      }
      if (hydrated) {
        lease.phOnly = false;
        lease.valsByKey = null;
        lease.descsByKey = null;
        __ksMarkLeaseLive();
      }
    }
  }
  return plan;
}
function __ksPlanGetProp(plan, objHandle, propIdx, curEpoch, wCount, thisHandle, thisLease) {
  if (propIdx >= plan.propNames.length) return __ksPlanBail;
  const keyId = plan.propKeyIds[propIdx];
  const propName = plan.propNames[propIdx];
  for (let i = 0; i < wCount; i++) {
    if (__ksPlanWHandle[i] === objHandle && __ksPlanWKey[i] === keyId) {
      if (objHandle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
      return __ksPlanWVal[i];
    }
  }
  if (thisLease !== undefined && objHandle === thisHandle && objHandle < 0) {
    const c = thisLease.ctor;
    if (keyId === c.k0 && (thisLease.mask & 1) !== 0) return thisLease.v0;
    if (keyId === c.k1 && (thisLease.mask & 2) !== 0) return thisLease.v1;
    if (keyId === c.k2 && (thisLease.mask & 4) !== 0) return thisLease.v2;
    if (keyId === c.k3 && (thisLease.mask & 8) !== 0) return thisLease.v3;
    return __ksPlanBail;
  }
  const lease = __ksLeaseForHandle(objHandle);
  if (lease === undefined || lease.epoch !== curEpoch) return __ksPlanBail;
  if (lease.newVals !== null && __ksReflectHas(lease.newVals, propName)) {
    const nv = lease.newVals[propName];
    const nt = typeof nv;
    if (nv !== null && nv !== undefined && nt !== "number" && nt !== "string" && nt !== "boolean") {
      return __ksPlanBail;
    }
    if (objHandle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
    return nv;
  }
  if (lease.flags === null || lease.vals === null) return __ksPlanBail;
  const fl = lease.flags[keyId];
  if (fl === undefined || (fl & 3) !== 1) return __ksPlanBail;
  const val = lease.vals[keyId];
  const vt = typeof val;
  if (val !== null && val !== undefined && vt !== "number" && vt !== "string" && vt !== "boolean") {
    return __ksPlanBail;
  }
  if (objHandle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
  return val;
}
// Execute a decoded scalar plan in JS; any unsupported state bails before mutation.
function __ksRunSmallPlan(plan, thisHandle, a0, a1, a2, a3, a4, argc, curEpoch, thisLease) {
  const flags = plan.flags;
  if (plan.pureNum === true) {
    if (plan.maxArg <= 4 && argc > plan.maxArg) {
      let numOk = true;
      if (argc > 0 && typeof a0 !== "number") numOk = false;
      if (numOk && argc > 1 && typeof a1 !== "number") numOk = false;
      if (numOk && argc > 2 && typeof a2 !== "number") numOk = false;
      if (numOk && argc > 3 && typeof a3 !== "number") numOk = false;
      if (numOk && argc > 4 && typeof a4 !== "number") numOk = false;
      if (numOk) {
        const n = __ksPlanNums;
        const st = plan.steps;
        const sc = plan.stepCount;
        const cs = plan.consts;
        for (let i = 0; i < sc; i++) {
          const w = st[i];
          const op = w & 255;
          const dst = (w >>> 8) & 255;
          const a = (w >>> 16) & 255;
          const b = (w >>> 24) & 255;
          if (op === 0) {
            n[dst] = a === 0 ? a0 : a === 1 ? a1 : a === 2 ? a2 : a === 3 ? a3 : a4;
          } else if (op === 2) {
            n[dst] = cs[a];
          } else if (op === 7) {
            n[dst] = n[a];
          } else if (op === 11) {
            n[dst] = n[a] + n[b];
          } else if (op === 12) {
            n[dst] = n[a] - n[b];
          } else if (op === 13) {
            n[dst] = n[a] * n[b];
          } else if (op === 14) {
            n[dst] = n[a] & n[b];
          } else if (op === 15) {
            n[dst] = n[a] | n[b];
          } else if (op === 16) {
            n[dst] = n[a] ^ n[b];
          } else if (op === 17) {
            n[dst] = n[a] << n[b];
          } else if (op === 18) {
            n[dst] = n[a] >> n[b];
          } else if (op === 19) {
            n[dst] = n[a] >>> n[b];
          } else if (op === 20) {
            n[dst] = n[a] + 1;
          } else if (op === 21) {
            n[dst] = n[a] - 1;
          } else if (op === 22) {
            n[dst] = -n[a];
          } else if (op === 23) {
            n[dst] = ~n[a];
          } else if (op === 28) {
            n[dst] = n[a] < n[b] ? 1 : 0;
          } else if (op === 29) {
            n[dst] = n[a] > n[b] ? 1 : 0;
          } else if (op === 30) {
            n[dst] = n[a] <= n[b] ? 1 : 0;
          } else if (op === 31) {
            n[dst] = n[a] >= n[b] ? 1 : 0;
          } else if (op === 37) {
            if (a === 255) return undefined;
            const rv = n[a];
            return plan.retBool === true ? rv !== 0 : rv;
          }
        }
      }
    }
  }
  if ((flags & 12) !== 0 && !__ksPlanEnvValid(plan, curEpoch)) return __ksPlanBail;
  const steps = plan.steps;
  const stepCount = plan.stepCount;
  const consts = plan.consts;
  const strConsts = plan.strConsts;
  const regCount = plan.regCount;
  if (plan.defInit !== true) {
    for (let i = 0; i < regCount; i++) {
      __ksPlanRegs[i] = undefined;
      __ksPlanTag[i] = 0;
    }
  }
  let wCount = 0;
  let pc = 0;
  while (pc < stepCount) {
    const stepIndex = pc;
    const w = steps[pc];
    pc += 1;
    const op = w & 255;
    const dst = (w >>> 8) & 255;
    const a = (w >>> 16) & 255;
    const b = (w >>> 24) & 255;
    switch (op) {
      case 0: {
        let v;
        if (a >= argc) {
          v = undefined;
        } else if (a === 0) {
          v = a0;
        } else if (a === 1) {
          v = a1;
        } else if (a === 2) {
          v = a2;
        } else if (a === 3) {
          v = a3;
        } else if (a === 4) {
          v = a4;
        } else {
          v = undefined;
        }
        const tv = typeof v;
        if (
          tv === "number" || tv === "string" || tv === "boolean" || v === undefined || v === null
        ) {
          __ksPlanRegs[dst] = v;
          __ksPlanTag[dst] = 0;
        } else if (tv === "object" && v !== null) {
          let h = __ksOurV8.get(v);
          if (h === undefined) h = __ksTargetHandles.get(v);
          if (h !== undefined && h < 0) h = __ksResolveHandle(v, h);
          if (h === undefined || h === 0) return __ksPlanBail;
          __ksPlanRegs[dst] = h;
          __ksPlanTag[dst] = 1;
        } else {
          return __ksPlanBail;
        }
        break;
      }
      case 1:
        if (thisHandle === 0) return __ksPlanBail;
        __ksPlanRegs[dst] = thisHandle;
        __ksPlanTag[dst] = 1;
        break;
      case 2:
        __ksPlanRegs[dst] = consts[a];
        __ksPlanTag[dst] = 0;
        break;
      case 3:
        __ksPlanRegs[dst] = a === 0 ? null : a === 1 ? true : a === 2 ? false : undefined;
        __ksPlanTag[dst] = 0;
        break;
      case 4:
        __ksPlanRegs[dst] = strConsts[b];
        __ksPlanTag[dst] = 0;
        break;
      case 5:
        if (a !== 0 || plan.envHandle === 0) return __ksPlanBail;
        __ksPlanRegs[dst] = plan.envHandle;
        __ksPlanTag[dst] = 1;
        break;
      case 7:
        __ksPlanRegs[dst] = __ksPlanRegs[a];
        __ksPlanTag[dst] = __ksPlanTag[a];
        break;
      case 8: {
        if (__ksPlanTag[b] !== 1) return __ksPlanBail;
        const v = __ksPlanGetProp(
          plan,
          __ksPlanRegs[b],
          a,
          curEpoch,
          wCount,
          thisHandle,
          thisLease,
        );
        if (v === __ksPlanBail) return __ksPlanBail;
        __ksPlanRegs[dst] = v;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 9: {
        if (__ksPlanTag[dst] !== 1 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const val = __ksPlanRegs[b];
        if (typeof val !== "number") return __ksPlanBail;
        if (a >= plan.propNames.length) return __ksPlanBail;
        const objHandle = __ksPlanRegs[dst];
        const keyId = plan.propKeyIds[a];
        if (thisLease !== undefined && objHandle === thisHandle && objHandle < 0) {
          const c = thisLease.ctor;
          if (keyId === c.k0 && (thisLease.mask & 1) !== 0) {
            thisLease.v0 = val;
            break;
          }
          if (keyId === c.k1 && (thisLease.mask & 2) !== 0) {
            thisLease.v1 = val;
            break;
          }
          if (keyId === c.k2 && (thisLease.mask & 4) !== 0) {
            thisLease.v2 = val;
            break;
          }
          if (keyId === c.k3 && (thisLease.mask & 8) !== 0) {
            thisLease.v3 = val;
            break;
          }
          return __ksPlanBail;
        }
        const lease = __ksLeaseForHandle(objHandle);
        if (
          lease === undefined ||
          lease.epoch !== curEpoch ||
          lease.flags === null ||
          lease.vals === null ||
          lease.newVals !== null ||
          (lease.flags[keyId] & 5) !== 5
        ) {
          return __ksPlanBail;
        }
        let staged = false;
        for (let i = 0; i < wCount; i++) {
          if (__ksPlanWHandle[i] === objHandle && __ksPlanWKey[i] === keyId) {
            __ksPlanWVal[i] = val;
            staged = true;
            break;
          }
        }
        if (!staged) {
          if (wCount >= 4) return __ksPlanBail;
          __ksPlanWHandle[wCount] = objHandle;
          __ksPlanWKey[wCount] = keyId;
          __ksPlanWVal[wCount] = val;
          wCount += 1;
        }
        break;
      }
      case 10:
        if (__ksPlanTag[a] !== 0) return __ksPlanBail;
        if (typeof __ksPlanRegs[a] !== "string") return __ksPlanBail;
        __ksPlanRegs[dst] = __ksPlanRegs[a].length;
        __ksPlanTag[dst] = 0;
        break;
      case 11: {
        if (__ksPlanTag[a] !== 0 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        const vb = __ksPlanRegs[b];
        if (typeof va === "number" && typeof vb === "number") {
          __ksPlanRegs[dst] = va + vb;
        } else if (typeof va === "string" && typeof vb === "number" && va.length <= 200) {
          __ksPlanRegs[dst] = va + vb;
        } else {
          return __ksPlanBail;
        }
        __ksPlanTag[dst] = 0;
        break;
      }
      case 12:
      case 13: {
        if (__ksPlanTag[a] !== 0 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        const vb = __ksPlanRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        __ksPlanRegs[dst] = op === 12 ? va - vb : va * vb;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 14:
      case 15:
      case 16:
      case 17:
      case 18:
      case 19: {
        if (__ksPlanTag[a] !== 0 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        const vb = __ksPlanRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        let r;
        if (op === 14) r = va & vb;
        else if (op === 15) r = va | vb;
        else if (op === 16) r = va ^ vb;
        else if (op === 17) r = va << vb;
        else if (op === 18) r = va >> vb;
        else r = va >>> vb;
        __ksPlanRegs[dst] = r;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 20:
      case 21:
      case 22:
      case 23: {
        if (__ksPlanTag[a] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        if (typeof va !== "number") return __ksPlanBail;
        let r;
        if (op === 20) r = va + 1;
        else if (op === 21) r = va - 1;
        else if (op === 22) r = -va;
        else r = ~va;
        __ksPlanRegs[dst] = r;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 24:
      case 25: {
        let eq;
        if (__ksPlanTag[a] !== __ksPlanTag[b]) {
          eq = false;
        } else {
          eq = __ksPlanRegs[a] === __ksPlanRegs[b];
        }
        __ksPlanRegs[dst] = op === 24 ? eq : !eq;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 28:
      case 29:
      case 30:
      case 31: {
        if (__ksPlanTag[a] !== 0 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        const vb = __ksPlanRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        let r;
        if (op === 28) r = va < vb;
        else if (op === 29) r = va > vb;
        else if (op === 30) r = va <= vb;
        else r = va >= vb;
        __ksPlanRegs[dst] = r;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 32: {
        if (a <= stepIndex || a > stepCount) return __ksPlanBail;
        pc = a;
        break;
      }
      case 33:
      case 34: {
        if (a <= stepIndex || a > stepCount) return __ksPlanBail;
        const truthy =
          __ksPlanTag[dst] === 1 ? true : !!__ksPlanRegs[dst];
        if (op === 33 ? !truthy : truthy) pc = a;
        break;
      }
      case 35: {
        if (__ksPlanTag[a] !== 0 || __ksPlanTag[b] !== 0) return __ksPlanBail;
        const va = __ksPlanRegs[a];
        const vb = __ksPlanRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        __ksPlanRegs[dst] = __ksMathImul(va, vb);
        __ksPlanTag[dst] = 0;
        break;
      }
      case 36: {
        if (thisHandle === 0) return __ksPlanBail;
        const v = __ksPlanGetProp(
          plan,
          thisHandle,
          a,
          curEpoch,
          wCount,
          thisHandle,
          thisLease,
        );
        if (v === __ksPlanBail) return __ksPlanBail;
        __ksPlanRegs[dst] = v;
        __ksPlanTag[dst] = 0;
        break;
      }
      case 37: {
        let result;
        if (a === 255) {
          result = undefined;
        } else {
          if (__ksPlanTag[a] === 1) return __ksPlanBail;
          result = __ksPlanRegs[a];
        }
        for (let i = 0; i < wCount; i++) {
          const wl = __ksLeaseForHandle(__ksPlanWHandle[i]);
          const wk = __ksPlanWKey[i];
          if (
            wl === undefined ||
            wl.epoch !== curEpoch ||
            wl.flags === null ||
            wl.vals === null ||
            (wl.flags[wk] & 5) !== 5
          ) {
            return __ksPlanBail;
          }
        }
        for (let i = 0; i < wCount; i++) {
          const wl = __ksLeaseForHandle(__ksPlanWHandle[i]);
          const wk = __ksPlanWKey[i];
          const wv = __ksPlanWVal[i];
          wl.vals[wk] = wv;
          wl.valsByKey = null;
          wl.descsByKey = null;
          wl.phOnly = false;
          if (wl.dirty === null) wl.dirty = __ksObjectCreate(null);
          wl.dirty[wk] = wv;
          __ksQueueDirtyLease(wl);
        }
        return result;
      }
      default:
        return __ksPlanBail;
    }
  }
  return __ksPlanBail;
}
function __ksPlanStore(h, value) {
  if (__ksJsPlans.size >= 1024) __ksJsPlans.clear();
  __ksJsPlans.set(h, value);
}
function __ksTryExportFnPlan(h, recvHandle) {
  if (!__ksPlanFnActive) return;
  const ok = __ksExportFnPlan(h, recvHandle === undefined ? 0 : recvHandle);
  if (ok !== 1) {
    __ksPlanStore(h, 0);
    return;
  }
  const plan = __ksDecodeSmallPlan(__ksLeaseEpochNow());
  __ksPlanStore(h, plan === null ? 0 : plan);
}
function __ksPlanExportAfter(h, recvHandle) {
  if (__ksDirtyLeaseCount === 0) __ksTryExportFnPlan(h, recvHandle);
}
function __ksTryExportAccPlan(lease, handle, keyId, isSetter, leaseFlags) {
  if ((leaseFlags & 1024) === 0 || !__ksPlanAccActive) return;
  if (lease === undefined || lease === null) {
    lease = __ksLeaseForHandle(handle);
    if (lease === undefined) return;
  }
  const map = isSetter ? lease.accSet : lease.accGet;
  if (map !== null && map[keyId] !== undefined) return;
  const curEpoch = __ksLeaseEpochNow();
  if (lease.epoch !== curEpoch) return;
  const ok = __ksExportAccPlan(handle, keyId, isSetter);
  let pl = 0;
  if (ok === 1) {
    const decoded = __ksDecodeSmallPlan(curEpoch);
    if (decoded !== null) pl = decoded;
  }
  if (lease.epoch !== curEpoch) return;
  if (isSetter) {
    if (lease.accSet === null) lease.accSet = __ksObjectCreate(null);
    lease.accSet[keyId] = pl;
  } else {
    if (lease.accGet === null) lease.accGet = __ksObjectCreate(null);
    lease.accGet[keyId] = pl;
  }
  lease.phOnly = false;
}
function __ksPlanTryFn(p, t, recvHandle, isMethod, a0, a1, a2, a3, a4, argc) {
  const flags = p.flags;
  let curEpoch = 0;
  if ((flags & 7) !== 0 || p.propNames.length !== 0) curEpoch = __ksLeaseEpochNow();
  let thisHandle = 0;
  let thisLease;
  if ((flags & 1) !== 0) {
    if (isMethod) {
      if (t === undefined || t === __ksBridgeGlobal) {
        thisHandle = recvHandle;
      } else if (t !== null && typeof t === "object") {
        const raw = __ksOurV8.get(t);
        if (raw !== undefined && raw < 0) {
          const lazy = t[__ksLazyPeekSym];
          if (lazy === undefined) {
            thisLease = undefined;
            thisHandle = 0;
          } else if (lazy.handle < 0) {
            thisLease = lazy;
            thisHandle = raw;
          } else {
            thisLease = undefined;
            thisHandle = __ksMaterializeProxy(t);
          }
        } else {
          thisHandle = raw || 0;
        }
      }
    } else if (t !== null && typeof t === "object") {
      const raw = __ksOurV8.get(t);
      if (raw !== undefined && raw < 0) {
        const lazy = t[__ksLazyPeekSym];
        if (lazy === undefined) {
          thisLease = undefined;
          thisHandle = 0;
        } else if (lazy.handle < 0) {
          thisLease = lazy;
          thisHandle = raw;
        } else {
          thisLease = undefined;
          thisHandle = __ksMaterializeProxy(t);
        }
      } else {
        thisHandle = raw || 0;
      }
    }
    if (thisHandle === 0) return __ksPlanBail;
  }
  return __ksRunSmallPlan(
    p,
    thisHandle,
    a0,
    a1,
    a2,
    a3,
    a4,
    argc,
    curEpoch,
    thisLease,
  );
}
function __ksCtorPlanStore(h, value) {
  if (__ksJsCtorPlans.size >= 256) __ksJsCtorPlans.clear();
  __ksJsCtorPlans.set(h, value);
}
function __ksCtorFast2Info(plan) {
  if (plan.propKeyIds.length !== 2) return null;
  const steps = plan.steps;
  const stepCount = plan.stepCount;
  if (stepCount === 0) return null;
  const prov = new __ksI8ArrayCtor(plan.regCount);
  let arg0 = -1;
  let arg1 = -1;
  let returned = false;
  for (let i = 0; i < stepCount; i++) {
    const w = steps[i];
    const op = w & 255;
    const dst = (w >>> 8) & 255;
    const a = (w >>> 16) & 255;
    const b = (w >>> 24) & 255;
    if (returned) return null;
    if (op === 0) {
      if (a > 1) return null;
      prov[dst] = a + 1;
    } else if (op === 1) {
      prov[dst] = -1;
    } else if (op === 7) {
      if (prov[a] === 0) return null;
      prov[dst] = prov[a];
    } else if (op === 9) {
      if (prov[dst] !== -1) return null;
      const src = prov[b];
      if (src !== 1 && src !== 2) return null;
      const argIndex = src - 1;
      if (a === 0) {
        if (arg0 !== -1) return null;
        arg0 = argIndex;
      } else if (a === 1) {
        if (arg1 !== -1) return null;
        arg1 = argIndex;
      } else {
        return null;
      }
    } else if (op === 37) {
      if (a !== 255 || i !== stepCount - 1) return null;
      returned = true;
    } else {
      return null;
    }
  }
  if (!returned || arg0 < 0 || arg1 < 0 || arg0 === arg1) return null;
  return [arg0, arg1];
}
function __ksTryExportCtorPlan(h) {
  if (!__ksPlanCtorActive) return;
  const ok = __ksExportCtorPlan(h);
  if (ok !== 1) {
    __ksCtorPlanStore(h, 0);
    return;
  }
  const curEpoch = __ksLeaseEpochNow();
  const plan = __ksDecodeSmallPlan(curEpoch);
  if (plan === null || (plan.flags & 64) === 0) {
    __ksCtorPlanStore(h, 0);
    return;
  }
  const methodKeyIds = plan.methodKeyIds;
  const methodFnHandles = plan.methodFnHandles;
  const methodNames = plan.methodNames;
  const methodWrappers = [];
  const methodMap = __ksObjectCreate(null);
  for (let i = 0; i < methodKeyIds.length; i++) {
    const w = __ksProtoMethodWrapper(methodFnHandles[i], 0, methodNames[i]);
    methodWrappers[i] = w;
    methodMap[methodKeyIds[i]] = w;
  }
  const propKeyIds = plan.propKeyIds;
  const propNames = plan.propNames;
  const fast2Info = __ksCtorFast2Info(plan);
  __ksCtorPlanStore(h, {
    ctorHandle: h,
    epoch: curEpoch,
    planEpoch: plan.planEpoch,
    ctorGen: __ksCtorPlanGen,
    plan,
    protoSlot: plan.protoSlot,
    methodKeyIds,
    methodFnHandles,
    methodWrappers,
    methodMap,
    propCount: propKeyIds.length,
    k0: propKeyIds[0] || 0,
    k1: propKeyIds[1] || 0,
    k2: propKeyIds[2] || 0,
    k3: propKeyIds[3] || 0,
    n0: propNames[0] || "",
    n1: propNames[1] || "",
    n2: propNames[2] || "",
    n3: propNames[3] || "",
    m0k: methodKeyIds.length > 0 ? methodKeyIds[0] : 0,
    m0n: methodNames.length > 0 ? methodNames[0] : "",
    m0fn: methodWrappers.length > 0 ? methodWrappers[0] : undefined,
    m1k: methodKeyIds.length > 1 ? methodKeyIds[1] : 0,
    m1n: methodNames.length > 1 ? methodNames[1] : "",
    m1fn: methodWrappers.length > 1 ? methodWrappers[1] : undefined,
    fast2: fast2Info !== null,
    fast2Arg0: fast2Info !== null ? fast2Info[0] : 0,
    fast2Arg1: fast2Info !== null ? fast2Info[1] : 1,
  });
}
function __ksCtorPlanValid(cp) {
  if (cp === null || cp === undefined) return false;
  if (cp.ctorGen !== __ksCtorPlanGen) return false;
  if (cp.epoch !== __ksLeaseEpochNow()) return false;
  const base = __ksPlanBufIndex();
  if (base < 0) return false;
  return (getUint32ArrayMemory0()[base + 170] >>> 0) === cp.planEpoch;
}
function __ksCtorPlanExportAfter(h) {
  if (__ksDirtyLeaseCount === 0) __ksTryExportCtorPlan(h);
}
const __ksCtorRegs = new Array(16);
const __ksCtorTags = new __ksU8ArrayCtor(16);
let __ksCtorV0 = undefined;
let __ksCtorV1 = undefined;
let __ksCtorV2 = undefined;
let __ksCtorV3 = undefined;
let __ksCtorMask = 0;
function __ksRunCtorPlan(plan, a0, a1, a2, a3, a4, argc) {
  const steps = plan.steps;
  const stepCount = plan.stepCount;
  const consts = plan.consts;
  const strConsts = plan.strConsts;
  const regCount = plan.regCount;
  __ksCtorV0 = undefined;
  __ksCtorV1 = undefined;
  __ksCtorV2 = undefined;
  __ksCtorV3 = undefined;
  __ksCtorMask = 0;
  for (let i = 0; i < regCount; i++) {
    __ksCtorRegs[i] = undefined;
    __ksCtorTags[i] = 0;
  }
  let pc = 0;
  while (pc < stepCount) {
    const stepIndex = pc;
    const w = steps[pc];
    pc += 1;
    const op = w & 255;
    const dst = (w >>> 8) & 255;
    const a = (w >>> 16) & 255;
    const b = (w >>> 24) & 255;
    switch (op) {
      case 0: {
        let v;
        if (a >= argc) v = undefined;
        else if (a === 0) v = a0;
        else if (a === 1) v = a1;
        else if (a === 2) v = a2;
        else if (a === 3) v = a3;
        else if (a === 4) v = a4;
        else v = undefined;
        const tv = typeof v;
        if ((tv === "object" && v !== null) || tv === "function" || tv === "symbol" ||
            tv === "bigint") {
          return __ksPlanBail;
        }
        __ksCtorRegs[dst] = v;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 1:
        __ksCtorRegs[dst] = undefined;
        __ksCtorTags[dst] = 2;
        break;
      case 2:
        __ksCtorRegs[dst] = consts[a];
        __ksCtorTags[dst] = 0;
        break;
      case 3:
        __ksCtorRegs[dst] = a === 0 ? null : a === 1 ? true : a === 2 ? false : undefined;
        __ksCtorTags[dst] = 0;
        break;
      case 4:
        __ksCtorRegs[dst] = strConsts[b];
        __ksCtorTags[dst] = 0;
        break;
      case 5:
        return __ksPlanBail;
      case 7:
        __ksCtorRegs[dst] = __ksCtorRegs[a];
        __ksCtorTags[dst] = __ksCtorTags[a];
        break;
      case 8: {
        if (__ksCtorTags[b] !== 2 || a >= plan.propKeyIds.length) return __ksPlanBail;
        if ((__ksCtorMask & (1 << a)) === 0) return __ksPlanBail;
        const cv = a === 0 ? __ksCtorV0 : a === 1 ? __ksCtorV1 : a === 2 ? __ksCtorV2 : __ksCtorV3;
        const vt = typeof cv;
        if (cv !== null && cv !== undefined && vt !== "number" && vt !== "string" &&
            vt !== "boolean") {
          return __ksPlanBail;
        }
        __ksCtorRegs[dst] = cv;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 9: {
        if (__ksCtorTags[dst] !== 2 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        if (a >= plan.propKeyIds.length) return __ksPlanBail;
        const val = __ksCtorRegs[b];
        const vt = typeof val;
        if (val !== null && val !== undefined && vt !== "number" && vt !== "string" &&
            vt !== "boolean") {
          return __ksPlanBail;
        }
        if (a === 0) __ksCtorV0 = val;
        else if (a === 1) __ksCtorV1 = val;
        else if (a === 2) __ksCtorV2 = val;
        else __ksCtorV3 = val;
        __ksCtorMask |= 1 << a;
        break;
      }
      case 10:
        if (__ksCtorTags[a] !== 0 || typeof __ksCtorRegs[a] !== "string") return __ksPlanBail;
        __ksCtorRegs[dst] = __ksCtorRegs[a].length;
        __ksCtorTags[dst] = 0;
        break;
      case 11: {
        if (__ksCtorTags[a] !== 0 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        const vb = __ksCtorRegs[b];
        if (typeof va === "number" && typeof vb === "number") {
          __ksCtorRegs[dst] = va + vb;
        } else if (typeof va === "string" && typeof vb === "number" && va.length <= 200) {
          __ksCtorRegs[dst] = va + vb;
        } else {
          return __ksPlanBail;
        }
        __ksCtorTags[dst] = 0;
        break;
      }
      case 12:
      case 13: {
        if (__ksCtorTags[a] !== 0 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        const vb = __ksCtorRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        __ksCtorRegs[dst] = op === 12 ? va - vb : va * vb;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 14:
      case 15:
      case 16:
      case 17:
      case 18:
      case 19: {
        if (__ksCtorTags[a] !== 0 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        const vb = __ksCtorRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        let r;
        if (op === 14) r = va & vb;
        else if (op === 15) r = va | vb;
        else if (op === 16) r = va ^ vb;
        else if (op === 17) r = va << vb;
        else if (op === 18) r = va >> vb;
        else r = va >>> vb;
        __ksCtorRegs[dst] = r;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 20:
      case 21:
      case 22:
      case 23: {
        if (__ksCtorTags[a] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        if (typeof va !== "number") return __ksPlanBail;
        let r;
        if (op === 20) r = va + 1;
        else if (op === 21) r = va - 1;
        else if (op === 22) r = -va;
        else r = ~va;
        __ksCtorRegs[dst] = r;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 24:
      case 25: {
        let eq;
        if (__ksCtorTags[a] !== __ksCtorTags[b]) eq = false;
        else eq = __ksCtorRegs[a] === __ksCtorRegs[b];
        __ksCtorRegs[dst] = op === 24 ? eq : !eq;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 28:
      case 29:
      case 30:
      case 31: {
        if (__ksCtorTags[a] !== 0 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        const vb = __ksCtorRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        let r;
        if (op === 28) r = va < vb;
        else if (op === 29) r = va > vb;
        else if (op === 30) r = va <= vb;
        else r = va >= vb;
        __ksCtorRegs[dst] = r;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 32: {
        if (a <= stepIndex || a > stepCount) return __ksPlanBail;
        pc = a;
        break;
      }
      case 33:
      case 34: {
        if (a <= stepIndex || a > stepCount) return __ksPlanBail;
        const truthy = __ksCtorTags[dst] !== 0 ? true : !!__ksCtorRegs[dst];
        if (op === 33 ? !truthy : truthy) pc = a;
        break;
      }
      case 35: {
        if (__ksCtorTags[a] !== 0 || __ksCtorTags[b] !== 0) return __ksPlanBail;
        const va = __ksCtorRegs[a];
        const vb = __ksCtorRegs[b];
        if (typeof va !== "number" || typeof vb !== "number") return __ksPlanBail;
        __ksCtorRegs[dst] = __ksMathImul(va, vb);
        __ksCtorTags[dst] = 0;
        break;
      }
      case 36: {
        if (a >= plan.propKeyIds.length) return __ksPlanBail;
        if ((__ksCtorMask & (1 << a)) === 0) return __ksPlanBail;
        const cv = a === 0 ? __ksCtorV0 : a === 1 ? __ksCtorV1 : a === 2 ? __ksCtorV2 : __ksCtorV3;
        const vt = typeof cv;
        if (cv !== null && cv !== undefined && vt !== "number" && vt !== "string" &&
            vt !== "boolean") {
          return __ksPlanBail;
        }
        __ksCtorRegs[dst] = cv;
        __ksCtorTags[dst] = 0;
        break;
      }
      case 37: {
        if (a !== 255) {
          if (__ksCtorTags[a] !== 0 || __ksCtorRegs[a] !== undefined) return __ksPlanBail;
        }
        return 1;
      }
      default:
        return __ksPlanBail;
    }
  }
  return __ksPlanBail;
}
function __ksLazyWriteOwn(handle, keyId, val) {
  let r;
  if (typeof val === "number") {
    r =
      __ksShimSetNumId !== null
        ? __ksShimSetNumId(handle, keyId, val)
        : __ksShimSetId(handle, keyId, 4, val);
  } else if (val === undefined) {
    r = __ksShimSetId(handle, keyId, 0, 0);
  } else if (val === null) {
    r = __ksShimSetId(handle, keyId, 1, 0);
  } else if (val === false) {
    r = __ksShimSetId(handle, keyId, 2, 0);
  } else if (val === true) {
    r = __ksShimSetId(handle, keyId, 3, 0);
  } else if (typeof val === "string") {
    const id = __ksLastStr === val ? __ksLastStrId : __ksStrToId.get(val);
    if (id !== undefined) {
      r = __ksSetIdStrId(handle, keyId, id);
    } else {
      const flag = __ksEncodeString(val);
      if (flag === 0) throw new TypeError("missing bridge string buffer");
      r =
        __ksShimSetStrBufId !== null
          ? __ksShimSetStrBufId(handle, keyId, flag)
          : __ksSetIdStrBuf(handle, keyId, flag);
    }
  } else {
    return;
  }
  if (r === 2) throw ks_bridge_take_ret();
}
function __ksLazyBindProxy(lz, proxy) {
  if (lz.proxyBound === true) return;
  if (proxy === undefined || proxy === null) return;
  const pt = typeof proxy;
  if (pt !== "object" && pt !== "function") return;
  if (lz.target === undefined || lz.target[__ksShellSelf] !== proxy) return;
  const realHandle = lz.handle;
  __ksOurV8.set(proxy, realHandle);
  __ks_v8_boa_slot_set(lz.slot, proxy);
  lz.mat.gen = __ksLeaseMapGen;
  lz.target[__ksShellLease] = lz.mat;
  __ksShellSelfDesc.value = proxy;
  __ksReflectDefine(lz.target, __ksShellSelf, __ksShellSelfDesc);
  __ksShellSelfDesc.value = undefined;
  lz.proxyBound = true;
}
function __ksMaterializeLazy(lz, proxyOpt, targetOpt) {
  if (lz.handle > 0) {
    if (lz.proxyBound === false && proxyOpt !== undefined) __ksLazyBindProxy(lz, proxyOpt);
    return lz.handle;
  }
  const c = lz.ctor;
  if (c === null || c === undefined || __ksMaterializeCtor === null) {
    throw new TypeError("failed to materialize instance");
  }
  const proxy = proxyOpt !== undefined && proxyOpt !== null ? proxyOpt : undefined;
  const target = targetOpt !== undefined ? targetOpt : lz.target;
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  const meta = __ksMetaIdx();
  const realHandle = __ksMaterializeCtor(c.ctorHandle);
  if (!(realHandle > 0)) throw new TypeError("failed to materialize instance");
  const mem = getUint32ArrayMemory0();
  const slot = mem[meta + 2] + mem[meta + 3] * 4294967296;
  const mask = lz.mask;
  let vals = __ksObjectCreate(null);
  let flags = __ksObjectCreate(null);
  const used = [];
  let count = 0;
  if ((mask & 1) !== 0 && c.k0 !== 0) {
    __ksLazyWriteOwn(realHandle, c.k0, lz.v0);
    vals[c.k0] = lz.v0;
    flags[c.k0] = 61;
    used[used.length] = c.k0;
    count += 1;
  }
  if ((mask & 2) !== 0 && c.k1 !== 0) {
    __ksLazyWriteOwn(realHandle, c.k1, lz.v1);
    vals[c.k1] = lz.v1;
    flags[c.k1] = 61;
    used[used.length] = c.k1;
    count += 1;
  }
  if ((mask & 4) !== 0 && c.k2 !== 0) {
    __ksLazyWriteOwn(realHandle, c.k2, lz.v2);
    vals[c.k2] = lz.v2;
    flags[c.k2] = 61;
    used[used.length] = c.k2;
    count += 1;
  }
  if ((mask & 8) !== 0 && c.k3 !== 0) {
    __ksLazyWriteOwn(realHandle, c.k3, lz.v3);
    vals[c.k3] = lz.v3;
    flags[c.k3] = 61;
    used[used.length] = c.k3;
    count += 1;
  }
  if (count === 0) {
    vals = null;
    flags = null;
  }
  const mat = {
    epoch: 0,
    handle: realHandle,
    gen: __ksLeaseMapGen,
    vals: vals,
    flags: flags,
    used: count === 0 ? null : used,
    usedFlags: flags,
    dirty: null,
    queued: false,
    count: count,
    keys: null,
    proto: undefined,
    protoSet: false,
    protoIsObj: false,
    newVals: null,
    syms: null,
    symCount: 0,
    idxBuf: null,
    idxKind: 0,
    idxLen: 0,
    idxDirty: false,
    idxTried: true,
    valsByKey: null,
    descsByKey: null,
    phOnly: false,
    accGet: null,
    accSet: null,
  };
  mat.epoch = __ksLeaseEpochNow();
  lz.handle = realHandle;
  lz.slot = slot;
  lz.mat = mat;
  lz.proxyBound = false;
  __ksTargetHandles.set(target, realHandle);
  if (proxy !== undefined) {
    __ksLazyBindProxy(lz, proxy);
  }
  if (__ksFinalReg !== undefined && __ksFinalReg !== null) {
    __ksDirectCall(__ksFrRegister, __ksFinalReg, target, slot);
  }
  __ksBoaLease.set(realHandle, mat);
  __ksLeaseMruInsert(realHandle, mat);
  if (__ksLazyLive > 0) __ksLazyLive -= 1;
  return realHandle;
}
function __ksMaterializeProxy(v) {
  if (v === null || (typeof v !== "object" && typeof v !== "function")) return 0;
  const raw = __ksOurV8.get(v);
  if (raw === undefined) return 0;
  if (raw >= 0) return raw;
  const lazy = v[__ksLazyPeekSym];
  if (lazy === undefined) return 0;
  if (lazy.handle > 0) {
    if (lazy.proxyBound === false) __ksLazyBindProxy(lazy, v);
    return lazy.handle;
  }
  return __ksMaterializeLazy(lazy, v, undefined);
}
function __ksLazyTrapGet(target, key, recv) {
  if (key === __ksLazyPeekSym) return target[__ksShellLease];
  const lz = target[__ksShellLease];
  if (lz === undefined) return __ksBridgeTrapGet(target, key, recv);
  if (lz.handle > 0) {
    if (lz.proxyBound === false && recv !== undefined) __ksLazyBindProxy(lz, recv);
    return __ksBridgeTrapGet(target, key, recv);
  }
  const self = target[__ksShellSelf];
  const ours =
    recv === undefined ||
    (self !== undefined ? self === recv : __ksOurV8.get(recv) === lz.handle);
  if (key === "__ks_boa_handle_unwrap_7f2a__") {
    return __ksMaterializeLazy(lz, ours ? recv : undefined, target);
  }
  if (typeof key === "string" && ours) {
    const c = lz.ctor;
    const mask = lz.mask;
    if (key === c.n0 && (mask & 1) !== 0) return lz.v0;
    if (key === c.n1 && (mask & 2) !== 0) return lz.v1;
    if (key === c.n2 && (mask & 4) !== 0) return lz.v2;
    if (key === c.n3 && (mask & 8) !== 0) return lz.v3;
    if (__ksCtorPlanValid(c)) {
      if (key === c.m0n && c.m0k !== 0) return c.m0fn;
      if (key === c.m1n && c.m1k !== 0) return c.m1fn;
      const k = __ksKeyIdObj[key];
      if (k !== undefined) {
        const m = c.methodMap[k];
        if (m !== undefined) return m;
      }
    }
  }
  __ksMaterializeLazy(lz, ours ? recv : undefined, target);
  return __ksBridgeTrapGet(target, key, recv);
}
function __ksLazyTrapSet(target, key, val, recv) {
  const lz = target[__ksShellLease];
  if (lz === undefined) return __ksBridgeTrapSet(target, key, val, recv);
  if (lz.handle > 0) {
    if (lz.proxyBound === false && recv !== undefined) __ksLazyBindProxy(lz, recv);
    return __ksBridgeTrapSet(target, key, val, recv);
  }
  const self = target[__ksShellSelf];
  const ours =
    recv === undefined ||
    (self !== undefined ? self === recv : __ksOurV8.get(recv) === lz.handle);
  if (typeof key === "string" && ours && key !== "__ks_boa_handle_unwrap_7f2a__") {
    const vt = typeof val;
    if (val === null || val === undefined || vt === "number" || vt === "boolean" ||
        vt === "string") {
      const c = lz.ctor;
      const mask = lz.mask;
      if (key === c.n0 && (mask & 1) !== 0) {
        lz.v0 = val;
        return true;
      }
      if (key === c.n1 && (mask & 2) !== 0) {
        lz.v1 = val;
        return true;
      }
      if (key === c.n2 && (mask & 4) !== 0) {
        lz.v2 = val;
        return true;
      }
      if (key === c.n3 && (mask & 8) !== 0) {
        lz.v3 = val;
        return true;
      }
    }
  }
  __ksMaterializeLazy(lz, ours ? recv : undefined, target);
  return __ksBridgeTrapSet(target, key, val, recv);
}
function __ksLazyTrapHas(target, key) {
  const lz = target[__ksShellLease];
  if (lz === undefined || lz.handle > 0) return __ksBridgeTrapHas(target, key);
  if (typeof key === "string") {
    const k = __ksKeyIdObj[key];
    if (k !== undefined) {
      const c = lz.ctor;
      if (k === c.k0 && (lz.mask & 1) !== 0) return true;
      if (k === c.k1 && (lz.mask & 2) !== 0) return true;
      if (k === c.k2 && (lz.mask & 4) !== 0) return true;
      if (k === c.k3 && (lz.mask & 8) !== 0) return true;
      if (__ksCtorPlanValid(c) &&
          (k === c.m0k || k === c.m1k || c.methodMap[k] !== undefined)) {
        return true;
      }
    }
  }
  __ksMaterializeLazy(lz, undefined, target);
  return __ksBridgeTrapHas(target, key);
}
function __ksLazyTrapOwnKeys(target) {
  const lz = target[__ksShellLease];
  if (lz === undefined || lz.handle > 0) return __ksBridgeTrapOwnKeys(target);
  const c = lz.ctor;
  const mask = lz.mask;
  const keys = [];
  if ((mask & 1) !== 0) keys[keys.length] = c.n0;
  if ((mask & 2) !== 0) keys[keys.length] = c.n1;
  if ((mask & 4) !== 0) keys[keys.length] = c.n2;
  if ((mask & 8) !== 0) keys[keys.length] = c.n3;
  return keys;
}
function __ksLazyTrapGopd(target, key) {
  const lz = target[__ksShellLease];
  if (lz === undefined || lz.handle > 0) {
    return __ksBridgeTrapGetOwnPropertyDescriptor(target, key);
  }
  if (typeof key === "string") {
    const k = __ksKeyIdObj[key];
    if (k !== undefined) {
      const c = lz.ctor;
      if (k === c.k0 && (lz.mask & 1) !== 0) {
        return { value: lz.v0, writable: true, enumerable: true, configurable: true };
      }
      if (k === c.k1 && (lz.mask & 2) !== 0) {
        return { value: lz.v1, writable: true, enumerable: true, configurable: true };
      }
      if (k === c.k2 && (lz.mask & 4) !== 0) {
        return { value: lz.v2, writable: true, enumerable: true, configurable: true };
      }
      if (k === c.k3 && (lz.mask & 8) !== 0) {
        return { value: lz.v3, writable: true, enumerable: true, configurable: true };
      }
    }
    return undefined;
  }
  __ksMaterializeLazy(lz, undefined, target);
  return __ksBridgeTrapGetOwnPropertyDescriptor(target, key);
}
function __ksLazyTrapGetProto(target) {
  const lz = target[__ksShellLease];
  if (lz === undefined || lz.handle > 0) return __ksBridgeTrapGetPrototypeOf(target);
  const c = lz.ctor;
  if (__ksCtorPlanValid(c)) {
    const p = __ksLeaseProxy(c.protoSlot);
    if (p !== undefined) return p;
  }
  __ksMaterializeLazy(lz, undefined, target);
  return __ksBridgeTrapGetPrototypeOf(target);
}
function __ksLazyTrapDeleteProperty(target, key) {
  const sl = target[__ksShellLease];
  if (sl !== undefined && sl.handle < 0) {
    __ksMaterializeLazy(sl, undefined, target);
  }
  const sh = __ksSharedHandler;
  if (sh !== undefined && sh !== null && typeof sh.deleteProperty === "function") {
    return __ksDirectCall(sh.deleteProperty, sh, target, key);
  }
  const lease = target[__ksShellLease];
  const mat = lease !== undefined && lease.mat !== undefined ? lease.mat : lease;
  if (mat !== undefined && typeof key === "string") {
    const keyId = __ksKeyIdObj[key];
    if (keyId !== undefined && mat.flags !== null && mat.flags !== undefined) {
      __ksReflectDelete(mat.flags, keyId);
      if (mat.vals !== null) __ksReflectDelete(mat.vals, keyId);
      if (mat.count > 0) mat.count -= 1;
      mat.keys = null;
      mat.valsByKey = null;
      mat.descsByKey = null;
      if (mat.descs !== undefined) __ksReflectDelete(mat.descs, keyId);
    }
  }
  return __ksReflectDelete(target, key);
}
function __ksLazyTrapDefineProperty(target, key, desc) {
  const sl = target[__ksShellLease];
  if (sl !== undefined && sl.handle < 0) {
    __ksMaterializeLazy(sl, undefined, target);
  }
  const sh = __ksSharedHandler;
  if (sh !== undefined && sh !== null && typeof sh.defineProperty === "function") {
    return __ksDirectCall(sh.defineProperty, sh, target, key, desc);
  }
  return __ksReflectDefine(target, key, desc);
}
function __ksLazyTrapSetPrototypeOf(target, proto) {
  const sl = target[__ksShellLease];
  if (sl !== undefined && sl.handle < 0) {
    __ksMaterializeLazy(sl, undefined, target);
  }
  const sh = __ksSharedHandler;
  if (sh !== undefined && sh !== null && typeof sh.setPrototypeOf === "function") {
    return __ksDirectCall(sh.setPrototypeOf, sh, target, proto);
  }
  return __ksReflectSetProto(target, proto);
}
function __ksLazyTrapIsExtensible(target) {
  const sl = target[__ksShellLease];
  if (sl !== undefined && sl.handle < 0) {
    __ksMaterializeLazy(sl, undefined, target);
  }
  const sh = __ksSharedHandler;
  if (sh !== undefined && sh !== null && typeof sh.isExtensible === "function") {
    return __ksDirectCall(sh.isExtensible, sh, target);
  }
  return __ksReflectIsExtensible(target);
}
function __ksLazyTrapPreventExtensions(target) {
  const sl = target[__ksShellLease];
  if (sl !== undefined && sl.handle < 0) {
    __ksMaterializeLazy(sl, undefined, target);
  }
  const sh = __ksSharedHandler;
  if (sh !== undefined && sh !== null && typeof sh.preventExtensions === "function") {
    return __ksDirectCall(sh.preventExtensions, sh, target);
  }
  return false;
}
const __ksLazySharedHandler = {
  get: __ksLazyTrapGet,
  set: __ksLazyTrapSet,
  has: __ksLazyTrapHas,
  ownKeys: __ksLazyTrapOwnKeys,
  getOwnPropertyDescriptor: __ksLazyTrapGopd,
  getPrototypeOf: __ksLazyTrapGetProto,
  setPrototypeOf: __ksLazyTrapSetPrototypeOf,
  deleteProperty: __ksLazyTrapDeleteProperty,
  defineProperty: __ksLazyTrapDefineProperty,
  isExtensible: __ksLazyTrapIsExtensible,
  preventExtensions: __ksLazyTrapPreventExtensions,
};
function __ksConstructLazyInstance(ctorPlan, a0, a1, a2, a3, a4, argc) {
  if (!__ksPlanCtorActive) return __ksPlanBail;
  let v0;
  let v1;
  let v2;
  let v3;
  let mask;
  if (ctorPlan.fast2 === true && argc <= 2) {
    const t0 = typeof a0;
    const t1 = typeof a1;
    if (
      (a0 !== null && a0 !== undefined && t0 !== "number" && t0 !== "string" &&
        t0 !== "boolean") ||
      (a1 !== null && a1 !== undefined && t1 !== "number" && t1 !== "string" &&
        t1 !== "boolean")
    ) {
      return __ksPlanBail;
    }
    v0 = ctorPlan.fast2Arg0 === 0 ? a0 : a1;
    v1 = ctorPlan.fast2Arg1 === 0 ? a0 : a1;
    v2 = undefined;
    v3 = undefined;
    mask = 3;
  } else {
    const ok = __ksRunCtorPlan(ctorPlan.plan, a0, a1, a2, a3, a4, argc);
    if (ok !== 1) return __ksPlanBail;
    v0 = __ksCtorV0;
    v1 = __ksCtorV1;
    v2 = __ksCtorV2;
    v3 = __ksCtorV3;
    mask = __ksCtorMask;
  }
  const target = { [__ksShellLease]: undefined, [__ksShellSelf]: undefined };
  const lazyHandle = --__ksLazyHandleSeq;
  const lazy = {
    handle: lazyHandle,
    ctor: ctorPlan,
    target: target,
    v0: v0,
    v1: v1,
    v2: v2,
    v3: v3,
    mask: mask,
  };
  target[__ksShellLease] = lazy;
  const proxy = new __ksProxyCtor(target, __ksLazySharedHandler);
  target[__ksShellSelf] = proxy;
  __ksOurV8.set(proxy, lazyHandle);
  __ksLazyLive += 1;
  return proxy;
}
let __ksCtorPlanRetry = false;
function __ksTryCtorPlanFast(h, a0, a1, a2, a3, a4, argc) {
  __ksCtorPlanRetry = false;
  if (!__ksPlanCtorActive && __ksJsCtorPlans.size === 0) return __ksPlanBail;
  const p = __ksJsCtorPlans.get(h);
  if (typeof p === "object" && p !== null) {
    if (__ksCtorPlanValid(p)) {
      return __ksConstructLazyInstance(p, a0, a1, a2, a3, a4, argc);
    }
    __ksJsCtorPlans.delete(h);
    if (__ksPlanCtorActive) {
      __ksJsCtorPlans.set(h, 1);
      __ksCtorPlanRetry = true;
    }
    return __ksPlanBail;
  }
  if (p === undefined) {
    if (__ksPlanCtorActive) __ksJsCtorPlans.set(h, 1);
  } else if (p === 1) {
    if (__ksPlanCtorActive) __ksCtorPlanRetry = true;
  }
  return __ksPlanBail;
}
function __ksWireValue(v) {
  if (v === null || v === undefined || __ksLazyLive === 0) return v;
  const t = typeof v;
  if (t !== "object" && t !== "function") return v;
  const h = __ksOurV8.get(v);
  if (h !== undefined && h < 0) {
    __ksMaterializeProxy(v);
    return v;
  }
  const th = __ksTargetHandles.get(v);
  if (th !== undefined && th < 0) __ksMaterializeProxy(v);
  return v;
}
function __ksWireThis(t, rh) {
  if (__ksLazyLive === 0) return rh;
  const s = t === __ksBridgeGlobal ? undefined : t;
  if (s !== null && s !== undefined && typeof s === "object") {
    const h = __ksOurV8.get(s);
    if (h !== undefined && h < 0) {
      const real = __ksMaterializeProxy(s);
      if (real > 0) return real;
    }
    const th = __ksTargetHandles.get(s);
    if (th !== undefined && th < 0) {
      const real2 = __ksMaterializeProxy(s);
      if (real2 > 0) return real2;
    }
  }
  return rh;
}
function __ksWireHandle(v) {
  if (v === null || v === undefined) return undefined;
  const t = typeof v;
  if (t !== "object" && t !== "function") return undefined;
  let h = __ksOurV8.get(v);
  if (h === undefined) h = __ksTargetHandles.get(v);
  if (h !== undefined && h < 0) {
    const real = __ksMaterializeProxy(v);
    if (real > 0) return real;
  }
  return h;
}
function __ksResolveHandle(v, h) {
  if (h !== undefined && h < 0) {
    const real = __ksMaterializeProxy(v);
    if (real > 0) return real;
  }
  return h;
}
function __ksCalled(result) {
  if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
  if (typeof result === "number" && result === result) {
    __ksHostVal = undefined;
    return result;
  }
  return __ksHostRet(result);
}
const __ksFnNameDesc = __ksObjectCreate(null);
__ksFnNameDesc.value = "";
__ksFnNameDesc.writable = false;
__ksFnNameDesc.enumerable = false;
__ksFnNameDesc.configurable = true;
const __ksFnMagicDesc = __ksObjectCreate(null);
__ksFnMagicDesc.value = undefined;
__ksFnMagicDesc.writable = true;
__ksFnMagicDesc.enumerable = true;
__ksFnMagicDesc.configurable = true;
let __ksMethodShims = null;
function __ksMethodDispatchShims() {
  if (__ksMethodShims === null) {
    __ksBindRawWasm();
    __ksMethodShims = __ks_bridge_tramp_shims()[2];
  }
  return __ksMethodShims;
}
function __ksBoaMethodCall5(fnHandle, recvHandle, thisArg, a0, a1, a2, a3, a4) {
  let planRetry = false;
  if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
    const p = __ksJsPlans.get(fnHandle);
    if (typeof p === "object" && p !== null) {
      const pr = __ksPlanTryFn(p, thisArg, recvHandle, true, a0, a1, a2, a3, a4, 5);
      if (pr !== __ksPlanBail) return pr;
      if (__ksPlanShouldRetry(p)) planRetry = true;
    } else if (p === undefined) {
      if (__ksPlanFnActive) __ksPlanStore(fnHandle, 1);
    } else if (p === 1) {
      planRetry = true;
    }
  }
  if (__ksLazyLive !== 0) {
    recvHandle = __ksWireThis(thisArg, recvHandle);
    thisArg = __ksWireValue(thisArg);
    a0 = __ksWireValue(a0);
    a1 = __ksWireValue(a1);
    a2 = __ksWireValue(a2);
    a3 = __ksWireValue(a3);
    a4 = __ksWireValue(a4);
  }
  if (__ksDirtyLeaseCount !== 0) {
    __ksFlushDirtyLeases();
    if (__ksBoaLeaseLive) __ksFlushBoaLeases();
  }
  if (thisArg === __ksBridgeGlobal) thisArg = undefined;
  let thisTag;
  let thisNum;
  if (thisArg === undefined) {
    thisTag = 10;
    thisNum = recvHandle;
  } else if (typeof thisArg === "number") {
    thisTag = 4;
    thisNum = thisArg;
  } else {
    thisTag = __ksValTag(thisArg);
    thisNum = thisTag >= 10 && thisTag <= 13 ? __ksArgHandle : thisTag === 4 ? thisArg : 0;
  }
  const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
  const n0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
  const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
  const n1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
  const t2 = typeof a2 === "number" ? 4 : __ksValTag(a2);
  const n2 = t2 >= 10 && t2 <= 13 ? __ksArgHandle : t2 === 4 ? a2 : 0;
  const t3 = typeof a3 === "number" ? 4 : __ksValTag(a3);
  const n3 = t3 >= 10 && t3 <= 13 ? __ksArgHandle : t3 === 4 ? a3 : 0;
  const t4 = typeof a4 === "number" ? 4 : __ksValTag(a4);
  const n4 = t4 >= 10 && t4 <= 13 ? __ksArgHandle : t4 === 4 ? a4 : 0;
  if (!(__ksScalarTag(thisTag) && __ksScalarTag(t0) && __ksScalarTag(t1) &&
      __ksScalarTag(t2) && __ksScalarTag(t3) && __ksScalarTag(t4))) {
    const mv = __ksMethodDispatchShims().mv(
      fnHandle,
      recvHandle,
      [a0, a1, a2, a3, a4],
      thisArg,
    );
    if (planRetry) __ksPlanExportAfter(fnHandle, recvHandle);
    return mv;
  }
  const tags =
    thisTag | (t0 << 4) | (t1 << 8) | (t2 << 12) | (t3 << 16) | (t4 << 20);
  const r = __ksCallS5(fnHandle, tags, thisNum, n0, n1, n2, n3, n4);
  if (r === r) {
    if (planRetry) __ksPlanExportAfter(fnHandle, recvHandle);
    return r;
  }
  const meta = __ksMetaIdx();
  if ((getUint32ArrayMemory0()[meta + 2] & 15) === 10) {
    const mv = __ksMethodDispatchShims().mv(
      fnHandle,
      recvHandle,
      [a0, a1, a2, a3, a4],
      thisArg,
    );
    if (planRetry) __ksPlanExportAfter(fnHandle, recvHandle);
    return mv;
  }
  const value = __ksV8Ret(r);
  if (planRetry) __ksPlanExportAfter(fnHandle, recvHandle);
  return value;
}
function __ksBoaMethodWrapper(fnHandle, recvHandle, name) {
  const md = __ksMethodDispatchShims();
  const m0 = md.m0;
  const m1 = md.m1;
  const m2 = md.m2;
  const m3 = md.m3;
  const f = function () {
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
        if (arguments.length === 5) {
          return __ksBoaMethodCall5(
            fnHandle,
            recvHandle,
            this,
            arguments[0],
            arguments[1],
            arguments[2],
            arguments[3],
            arguments[4],
          );
        }
        return md.mv(fnHandle, recvHandle, __ksArraySliceFn(arguments), this);
    }
  };
  __ksFnNameDesc.value = name;
  __ksReflectDefine(f, "name", __ksFnNameDesc);
  __ksFnMagicDesc.value = fnHandle;
  __ksReflectDefine(f, "__ks_boa_handle_unwrap_7f2a__", __ksFnMagicDesc);
  __ksOurV8.set(f, fnHandle);
  __ksChainUnsafe.add(f);
  return f;
}
function __ksProtoMethodWrapper(fnHandle, recvHandle, name) {
  if (__ksProtoMethodWrappers === null) __ksProtoMethodWrappers = __ksPrivMapNew();
  let entry = __ksProtoMethodWrappers.get(fnHandle);
  let fn;
  if (entry !== undefined && entry.name === name) {
    fn = entry.fn !== null ? entry.fn : __ksDirectCall(__ksWeakRefDeref, entry.weak);
  }
  if (fn === undefined) {
    const md = __ksMethodDispatchShims();
    const m0 = md.m0;
    const m1 = md.m1;
    const m2 = md.m2;
    const m3 = md.m3;
    const slot = { name: name, recv: recvHandle, weak: null, fn: null };
    const f = function () {
      let t = this;
      if (t === __ksBridgeGlobal) t = undefined;
      let rh = slot.recv;
      if (t !== undefined && t !== null && (typeof t === "object" || typeof t === "function")) {
        const h = __ksOurV8.get(t);
        if (h !== undefined) rh = h;
      }
      switch (arguments.length) {
        case 0:
          return m0(fnHandle, rh, t);
        case 1:
          return m1(fnHandle, rh, t, arguments[0]);
        case 2:
          return m2(fnHandle, rh, t, arguments[0], arguments[1]);
        case 3:
          return m3(fnHandle, rh, t, arguments[0], arguments[1], arguments[2]);
        default:
          if (arguments.length === 5) {
            return __ksBoaMethodCall5(
              fnHandle,
              rh,
              t,
              arguments[0],
              arguments[1],
              arguments[2],
              arguments[3],
              arguments[4],
            );
          }
          return md.mv(fnHandle, rh, __ksArraySliceFn(arguments), t);
      }
    };
    __ksFnNameDesc.value = name;
    __ksReflectDefine(f, "name", __ksFnNameDesc);
    __ksFnMagicDesc.value = fnHandle;
    __ksReflectDefine(f, "__ks_boa_handle_unwrap_7f2a__", __ksFnMagicDesc);
    __ksOurV8.set(f, fnHandle);
    __ksChainUnsafe.add(f);
    slot.fn = f;
    if (__ksWeakRefCtor !== null) slot.weak = __ksNewWeakRef(f);
    entry = slot;
    __ksProtoMethodWrappers.set(fnHandle, entry);
    fn = f;
    if (__ksFinalReg !== undefined && __ksFinalReg !== null) {
      __ksDirectCall(__ksFrRegister, __ksFinalReg, fn, 4503599627370496 + fnHandle);
    }
  } else {
    entry.recv = recvHandle;
  }
  return fn;
}
function __ks_boa_lease_delete_key(handle, key) {
  __ksCtorPlanGen = (__ksCtorPlanGen + 1) | 0;
  let safe = true;
  if (__ksBoaLease.size !== 0) {
    __ksBoaLease.forEach(function (other) {
      if (!safe || other.handle === handle) return;
      if (other.protoSet && other.proto !== undefined && other.proto !== null) {
        const p = __ksDirectCall(__ksWeakRefDeref, other.proto);
        if (p !== undefined && __ksOurV8.get(p) === handle) {
          safe = false;
          return;
        }
      }
      if (other.flags !== null) {
        for (const keyId in other.flags) {
          const fl = other.flags[keyId];
          if (fl !== undefined && (fl & 3) !== 0 && (fl & 32) === 0) {
            safe = false;
            return;
          }
        }
      }
    });
  }
  if (!safe) return false;
  const lease = __ksLeaseForHandle(handle);
  if (lease === undefined) return true;
  lease.phOnly = false;
  lease.valsByKey = null;
  lease.descsByKey = null;
  lease.idxBuf = null;
  lease.idxKind = 0;
  lease.idxLen = 0;
  lease.idxDirty = false;
  lease.idxTried = true;
  if (lease.descs !== undefined) lease.descs = undefined;
  if (typeof key === "string") {
    if (lease.newVals !== null) {
      const nv = lease.newVals[key];
      if (nv !== undefined || key in lease.newVals) {
        __ksReflectDelete(lease.newVals, key);
      }
    }
    const keyId = __ksKeyIdObj[key];
    if (keyId !== undefined) {
      if (lease.flags !== null && lease.flags[keyId] !== undefined) {
        __ksReflectDelete(lease.flags, keyId);
        if (lease.count > 0) lease.count -= 1;
      }
      if (lease.vals !== null && lease.vals[keyId] !== undefined) {
        __ksReflectDelete(lease.vals, keyId);
      }
    }
    if (lease.accGet !== null && lease.accGet[keyId] !== undefined) {
      __ksReflectDelete(lease.accGet, keyId);
    }
    if (lease.accSet !== null && lease.accSet[keyId] !== undefined) {
      __ksReflectDelete(lease.accSet, keyId);
    }
    if (lease.keys !== null) lease.keys = null;
  } else {
    if (lease.syms !== null && lease.syms.get(key) !== undefined) {
      lease.syms.delete(key);
      if (lease.symCount > 0) lease.symCount -= 1;
    }
    if (lease.newVals !== null) {
      const nv = lease.newVals[key];
      if (nv !== undefined || key in lease.newVals) {
        __ksReflectDelete(lease.newVals, key);
      }
    }
  }
  return true;
}
function __ks_boa_lease_invalidate_key(key) {
  if (__ksBoaLease.size === 0) return;
  const isStr = typeof key === "string";
  const keyId = isStr ? __ksKeyIdObj[key] : undefined;
  __ksBoaLease.forEach(function (lease) {
    lease.valsByKey = null;
    lease.descsByKey = null;
    if (isStr && lease.newVals !== null) {
      const nv = lease.newVals[key];
      if (nv !== undefined || key in lease.newVals) {
        lease.phOnly = false;
        __ksReflectDelete(lease.newVals, key);
      }
    }
    if (isStr && keyId !== undefined && lease.accGet !== null &&
        lease.accGet[keyId] !== undefined) {
      __ksReflectDelete(lease.accGet, keyId);
    }
    if (isStr && keyId !== undefined && lease.accSet !== null &&
        lease.accSet[keyId] !== undefined) {
      __ksReflectDelete(lease.accSet, keyId);
    }
    if (keyId !== undefined && lease.flags !== null && lease.flags[keyId] !== undefined) {
      lease.phOnly = false;
      __ksReflectDelete(lease.flags, keyId);
      if (lease.vals !== null && lease.vals[keyId] !== undefined) {
        __ksReflectDelete(lease.vals, keyId);
      }
      if (lease.descs !== undefined && lease.descs[keyId] !== undefined) {
        __ksReflectDelete(lease.descs, keyId);
      }
      if (lease.count > 0) lease.count -= 1;
    }
  });
}
let __ksConstructPackIdxCache = -1;
function __ksConstructPackIdx() {
  let idx = __ksConstructPackIdxCache;
  if (idx < 0) {
    if (typeof wasm.ks_bridge_construct_pack_ptr !== "function") return -1;
    idx = wasm.ks_bridge_construct_pack_ptr() >>> 2;
    __ksConstructPackIdxCache = idx;
  }
  return idx;
}
const __ksConstructKeyIds = __ksObjectCreate(null);
function __ksPackConstructProps(v) {
  const packIdx = __ksConstructPackIdx();
  if (packIdx < 0) return;
  const keys = __ksObjectKeys(v);
  const limit = keys.length < 16 ? keys.length : 16;
  let count = 0;
  for (let i = 0; i < limit && count < 8; i++) {
    const key = keys[i];
    let keyId = __ksConstructKeyIds[key];
    if (keyId === undefined) {
      keyId = __ksBoaKeyIds.get(key);
      if (keyId === undefined) continue;
      __ksConstructKeyIds[key] = keyId;
    }
    const desc = __ksReflectGopd(v, key);
    if (desc === undefined || !__ksHasOwnFn(desc, "value") || desc.writable !== true) continue;
    const val = desc.value;
    const t = typeof val;
    let tag = 0;
    let lo = 0;
    let hi = 0;
    if (val === undefined) tag = 0;
    else if (val === null) tag = 1;
    else if (val === false) tag = 2;
    else if (val === true) tag = 3;
    else if (t === "number") {
      tag = 4;
      __ksF64Bits[0] = val;
      lo = __ksF64Words[0];
      hi = __ksF64Words[1];
    } else if (t === "string") {
      const id = __ksStrToId.get(val);
      if (id === undefined) continue;
      tag = 5;
      lo = id;
    } else continue;
    const mem = getUint32ArrayMemory0();
    const base = packIdx + 1 + count * 4;
    mem[base] = keyId;
    mem[base + 1] = tag | 16 | (desc.enumerable === true ? 32 : 0) |
      (desc.configurable === true ? 64 : 0);
    mem[base + 2] = lo >>> 0;
    mem[base + 3] = hi >>> 0;
    count += 1;
  }
  getUint32ArrayMemory0()[packIdx] = count;
}
function __ksPureIsSpace(c) {
  return c === 32 || c === 9 || c === 10 || c === 13 || c === 12 || c === 11;
}
function __ksPureIdentStart(c) {
  return (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 95 || c === 36;
}
function __ksPureIdentPart(c) {
  return __ksPureIdentStart(c) || (c >= 48 && c <= 57);
}
function __ksParsePureCtorKeys(ctor) {
  if (__ksIsProxy(ctor) || __ksReflectGetProto(ctor) !== __ksFnProto) return null;
  let src;
  try {
    src = __ksDirectCall(__ksFnToString, ctor);
  } catch (e) {
    return null;
  }
  if (typeof src !== "string" || src.length === 0 || src.length > 512) return null;
  const len = src.length;
  for (let i = 0; i < len; i++) {
    const ch = __ksStrCharCodeAt(src, i);
    if (ch === 35 || ch === 96) return null;
  }
  let pos = 0;
  const params = [];
  let paramCount = 0;
  const skipWs = function () {
    while (pos < len) {
      const c = __ksStrCharCodeAt(src, pos);
      if (!__ksPureIsSpace(c)) break;
      pos += 1;
    }
  };
  const identAt = function () {
    if (pos >= len) return null;
    const c0 = __ksStrCharCodeAt(src, pos);
    if (!__ksPureIdentStart(c0)) return null;
    const start = pos;
    pos += 1;
    while (pos < len) {
      const c = __ksStrCharCodeAt(src, pos);
      if (!__ksPureIdentPart(c)) break;
      pos += 1;
    }
    return __ksDirectCall(__ksOrigStrSlice, src, start, pos);
  };
  const skipString = function (quote) {
    pos += 1;
    while (pos < len) {
      const c = __ksStrCharCodeAt(src, pos);
      if (c === 92) {
        if (pos + 1 >= len) return false;
        pos += 2;
        continue;
      }
      if (c === quote) {
        pos += 1;
        return true;
      }
      if (c === 10 || c === 13) return false;
      pos += 1;
    }
    return false;
  };
  const skipBalanced = function (open, close) {
    let depth = 0;
    while (pos < len) {
      const c = __ksStrCharCodeAt(src, pos);
      if (c === 39 || c === 34) {
        if (!skipString(c)) return false;
        continue;
      }
      if (c === 47) {
        if (pos + 1 >= len) return false;
        const n = __ksStrCharCodeAt(src, pos + 1);
        if (n === 47) {
          pos += 2;
          while (pos < len) {
            const lc = __ksStrCharCodeAt(src, pos);
            if (lc === 10 || lc === 13) break;
            pos += 1;
          }
          continue;
        }
        if (n === 42) {
          pos += 2;
          let closed = false;
          while (pos + 1 < len) {
            if (
              __ksStrCharCodeAt(src, pos) === 42 &&
              __ksStrCharCodeAt(src, pos + 1) === 47
            ) {
              pos += 2;
              closed = true;
              break;
            }
            pos += 1;
          }
          if (!closed) return false;
          continue;
        }
        return false;
      }
      if (c === open) {
        depth += 1;
        pos += 1;
        continue;
      }
      if (c === close) {
        depth -= 1;
        pos += 1;
        if (depth === 0) return true;
        if (depth < 0) return false;
        continue;
      }
      pos += 1;
    }
    return false;
  };
  const parsePrimary = function () {
    skipWs();
    if (pos >= len) return false;
    const c = __ksStrCharCodeAt(src, pos);
    if (c === 40) {
      pos += 1;
      if (!parseExpr()) return false;
      skipWs();
      if (pos >= len || __ksStrCharCodeAt(src, pos) !== 41) return false;
      pos += 1;
      return true;
    }
    if (c >= 48 && c <= 57) {
      while (pos < len) {
        const d = __ksStrCharCodeAt(src, pos);
        if (d < 48 || d > 57) break;
        pos += 1;
      }
      if (pos < len && __ksStrCharCodeAt(src, pos) === 46) {
        pos += 1;
        const dStart = pos;
        while (pos < len) {
          const d = __ksStrCharCodeAt(src, pos);
          if (d < 48 || d > 57) break;
          pos += 1;
        }
        if (pos === dStart) return false;
      }
      if (pos < len) {
        const n = __ksStrCharCodeAt(src, pos);
        if (__ksPureIdentPart(n) || n === 46) return false;
      }
      return true;
    }
    if (__ksPureIdentStart(c)) {
      const name = identAt();
      if (name === null) return false;
      if (name === "true" || name === "false" || name === "null" || name === "undefined") {
        return true;
      }
      for (let i = 0; i < paramCount; i++) {
        if (params[i] === name) return true;
      }
      return false;
    }
    return false;
  };
  const parseUnary = function () {
    skipWs();
    if (pos >= len) return false;
    const c = __ksStrCharCodeAt(src, pos);
    if (c === 43 || c === 45 || c === 126 || c === 33) {
      if (pos + 1 < len) {
        const n = __ksStrCharCodeAt(src, pos + 1);
        if ((c === 43 && n === 43) || (c === 45 && n === 45)) return false;
      }
      pos += 1;
      return parseUnary();
    }
    return parsePrimary();
  };
  const parseExpr = function () {
    if (!parseUnary()) return false;
    while (true) {
      const save = pos;
      skipWs();
      if (pos >= len) {
        pos = save;
        return true;
      }
      const c = __ksStrCharCodeAt(src, pos);
      let opLen = 0;
      if (
        c === 43 || c === 45 || c === 42 || c === 47 || c === 37 ||
        c === 124 || c === 38 || c === 94
      ) {
        const n = pos + 1 < len ? __ksStrCharCodeAt(src, pos + 1) : 0;
        if (
          (c === 43 && n === 43) || (c === 45 && n === 45) ||
          (c === 42 && n === 42) || (c === 124 && n === 124) ||
          (c === 38 && n === 38) || (c === 47 && (n === 47 || n === 42))
        ) {
          return false;
        }
        opLen = 1;
      } else if (c === 60) {
        if (pos + 1 < len && __ksStrCharCodeAt(src, pos + 1) === 60) {
          opLen = 2;
        } else {
          pos = save;
          return true;
        }
      } else if (c === 62) {
        if (
          pos + 2 < len &&
          __ksStrCharCodeAt(src, pos + 1) === 62 &&
          __ksStrCharCodeAt(src, pos + 2) === 62
        ) {
          opLen = 3;
        } else if (pos + 1 < len && __ksStrCharCodeAt(src, pos + 1) === 62) {
          opLen = 2;
        } else {
          pos = save;
          return true;
        }
      } else {
        pos = save;
        return true;
      }
      pos += opLen;
      if (!parseUnary()) return false;
    }
  };
  const parseParams = function () {
    paramCount = 0;
    skipWs();
    if (pos < len && __ksStrCharCodeAt(src, pos) === 41) {
      pos += 1;
      return true;
    }
    while (true) {
      skipWs();
      if (paramCount >= 3) return false;
      const name = identAt();
      if (name === null) return false;
      if (name === "this" || name === "arguments" || name === "eval") return false;
      for (let i = 0; i < paramCount; i++) {
        if (params[i] === name) return false;
      }
      params[paramCount] = name;
      paramCount += 1;
      skipWs();
      if (pos >= len) return false;
      const c = __ksStrCharCodeAt(src, pos);
      if (c === 44) {
        pos += 1;
        continue;
      }
      if (c === 41) {
        pos += 1;
        return true;
      }
      return false;
    }
  };
  const parseCtorBody = function () {
    skipWs();
    if (pos < len && (__ksStrCharCodeAt(src, pos) === 34 || __ksStrCharCodeAt(src, pos) === 39)) {
      const quote = __ksStrCharCodeAt(src, pos);
      const s = pos + 1;
      if (
        s + 10 < len &&
        __ksStrCharCodeAt(src, s) === 117 &&
        __ksStrCharCodeAt(src, s + 1) === 115 &&
        __ksStrCharCodeAt(src, s + 2) === 101 &&
        __ksStrCharCodeAt(src, s + 3) === 32 &&
        __ksStrCharCodeAt(src, s + 4) === 115 &&
        __ksStrCharCodeAt(src, s + 5) === 116 &&
        __ksStrCharCodeAt(src, s + 6) === 114 &&
        __ksStrCharCodeAt(src, s + 7) === 105 &&
        __ksStrCharCodeAt(src, s + 8) === 99 &&
        __ksStrCharCodeAt(src, s + 9) === 116 &&
        __ksStrCharCodeAt(src, s + 10) === quote
      ) {
        pos = s + 11;
        skipWs();
        if (pos >= len || __ksStrCharCodeAt(src, pos) !== 59) return null;
        pos += 1;
      }
    }
    const keysOut = [];
    let keyCount = 0;
    let stmtCount = 0;
    while (true) {
      skipWs();
      if (pos >= len) return null;
      if (__ksStrCharCodeAt(src, pos) === 125) {
        pos += 1;
        if (keyCount === 0) return null;
        return keysOut;
      }
      if (stmtCount >= 4) return null;
      const kw = identAt();
      if (kw !== "this") return null;
      skipWs();
      if (pos >= len || __ksStrCharCodeAt(src, pos) !== 46) return null;
      pos += 1;
      skipWs();
      const keyName = identAt();
      if (keyName === null) return null;
      if (keyName === "__proto__" || keyName === "constructor" || keyName === "prototype") {
        return null;
      }
      for (let i = 0; i < keyCount; i++) {
        if (keysOut[i] === keyName) return null;
      }
      skipWs();
      if (pos >= len || __ksStrCharCodeAt(src, pos) !== 61) return null;
      if (pos + 1 < len) {
        const eqNext = __ksStrCharCodeAt(src, pos + 1);
        if (eqNext === 61 || eqNext === 62) return null;
      }
      pos += 1;
      if (!parseExpr()) return null;
      keysOut[keyCount] = keyName;
      keyCount += 1;
      stmtCount += 1;
      let sawNewline = false;
      while (pos < len) {
        const c = __ksStrCharCodeAt(src, pos);
        if (!__ksPureIsSpace(c)) break;
        if (c === 10 || c === 13) sawNewline = true;
        pos += 1;
      }
      if (pos >= len) return null;
      const term = __ksStrCharCodeAt(src, pos);
      if (term === 59) {
        pos += 1;
      } else if (term !== 125 && !sawNewline) {
        return null;
      }
    }
  };
  skipWs();
  const keyword = identAt();
  let keys = null;
  if (keyword === "class") {
    skipWs();
    const className = identAt();
    if (className === null) return null;
    skipWs();
    if (pos >= len || __ksStrCharCodeAt(src, pos) !== 123) return null;
    pos += 1;
    let ctorSeen = false;
    while (true) {
      skipWs();
      if (pos >= len) return null;
      if (__ksStrCharCodeAt(src, pos) === 125) {
        pos += 1;
        if (!ctorSeen) return null;
        break;
      }
      let memberName = identAt();
      if (memberName === null) return null;
      if (memberName === "static" || memberName === "async") return null;
      const afterName = pos;
      let accessor = false;
      if (memberName === "get" || memberName === "set") {
        if (afterName < len && __ksPureIsSpace(__ksStrCharCodeAt(src, afterName))) {
          skipWs();
          const accName = identAt();
          if (accName === null) return null;
          if (accName === "static" || accName === "async" || accName === "constructor") {
            return null;
          }
          memberName = accName;
          accessor = true;
        }
      }
      skipWs();
      if (pos >= len || __ksStrCharCodeAt(src, pos) !== 40) return null;
      if (!accessor && memberName === "constructor") {
        if (ctorSeen) return null;
        ctorSeen = true;
        pos += 1;
        if (!parseParams()) return null;
        skipWs();
        if (pos >= len || __ksStrCharCodeAt(src, pos) !== 123) return null;
        pos += 1;
        keys = parseCtorBody();
        if (keys === null) return null;
      } else {
        if (!skipBalanced(40, 41)) return null;
        skipWs();
        if (pos >= len || __ksStrCharCodeAt(src, pos) !== 123) return null;
        if (!skipBalanced(123, 125)) return null;
      }
    }
  } else if (keyword === "function") {
    skipWs();
    if (pos < len && __ksPureIdentStart(__ksStrCharCodeAt(src, pos))) {
      const fnName = identAt();
      if (fnName === null) return null;
    }
    skipWs();
    if (pos >= len || __ksStrCharCodeAt(src, pos) !== 40) return null;
    pos += 1;
    if (!parseParams()) return null;
    skipWs();
    if (pos >= len || __ksStrCharCodeAt(src, pos) !== 123) return null;
    pos += 1;
    keys = parseCtorBody();
    if (keys === null) return null;
  } else {
    return null;
  }
  skipWs();
  if (pos !== len) return null;
  return keys;
}
function __ksCheckPureCtor(ctor) {
  __ksPureProto = null;
  __ksPureKeys = null;
  __ksPureImmutableProto = false;
  if (!__ksProxyTrackingActive || typeof ctor !== "function") return false;
  if (__ksIsProxy(ctor) || __ksReflectGetProto(ctor) !== __ksFnProto) return false;
  let keys = __ksDirectCall(__ksWmGet, __ksV8PureCtor, ctor);
  if (keys === undefined) {
    keys = __ksParsePureCtorKeys(ctor);
    __ksDirectCall(__ksWmSet, __ksV8PureCtor, ctor, keys);
  }
  if (keys === null) return false;
  if (__ksIsProxy(ctor) || __ksReflectGetProto(ctor) !== __ksFnProto) return false;
  const pd = __ksReflectGopd(ctor, "prototype");
  if (pd === undefined || !__ksHasOwnFn(pd, "value")) return false;
  const immutableProto = !pd.writable && !pd.configurable;
  const proto = pd.value;
  if (proto === null || typeof proto !== "object" || __ksIsProxy(proto)) return false;
  if (__ksReflectGetProto(proto) !== __ksObjectProto || __ksChainUnsafe.has(__ksObjectProto)) {
    return false;
  }
  if (
    proto === __ksPromiseProto ||
    __ksIntrinsicProtos === null ||
    __ksIntrinsicProtos.get(proto) !== undefined
  ) {
    return false;
  }
  if (__ksPromiseCtor !== null) {
    const phd = __ksReflectGopd(__ksPromiseCtor, __ksSymbolHasInstance);
    if (phd !== undefined) {
      if (!__ksHasOwnFn(phd, "value") || phd.value !== __ksFnHasInstance) return false;
    } else {
      const fhd = __ksReflectGopd(__ksFnProto, __ksSymbolHasInstance);
      if (
        fhd === undefined ||
        !__ksHasOwnFn(fhd, "value") ||
        fhd.value !== __ksFnHasInstance
      ) {
        return false;
      }
    }
  }
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    if (__ksReflectGopd(proto, k) !== undefined) return false;
    if (__ksReflectGopd(__ksObjectProto, k) !== undefined) return false;
  }
  __ksPureProto = proto;
  __ksPureKeys = keys;
  __ksPureImmutableProto = immutableProto;
  return true;
}
function __ksConstructPureCached(slot, v, preSlot, preWeak) {
  if (v === null || typeof v !== "object") {
    __ksPureCtorEpoch = 0;
    return __ksConstructHotResult(v, preSlot, preWeak);
  }
  const pb = __ksPlanBufIndex();
  const mem = getUint32ArrayMemory0();
  if (pb >= 0 && pb + 20 < mem.length) mem[pb + 20] = 0;
  if (pb < 0 || pb + 20 >= mem.length) return __ksConstructHotResult(v, preSlot, preWeak);
  const ps = preSlot >>> 0;
  if (ps === __ksPureCtorSlot) __ksPureCtorEpoch = 0;
  __ksV8MirrorGenBump(ps);
  __ksV8Mirror[ps] = v;
  __ksV8MirrorSlots.set(v, ps);
  __ksV8BoaCache.set(v, preWeak);
  const keys = __ksPureCtorKeys;
  const keyIds = __ksPureCtorKeyIds;
  let propCount = 0;
  for (let i = 0; i < keys.length; i++) {
    const kid = keyIds[i];
    if (kid === 0) continue;
    const val = v[keys[i]];
    let tag = 0;
    if (val === undefined) tag = 0;
    else if (val === null) tag = 1;
    else if (val === false) tag = 2;
    else if (val === true) tag = 3;
    else if (typeof val === "number") tag = 4;
    else continue;
    const base = pb + 4 + propCount * 4;
    mem[base] = kid >>> 0;
    mem[base + 1] = ((7 << 8) | tag) >>> 0;
    if (tag === 4) {
      __ksF64Bits[0] = val;
      mem[base + 2] = __ksF64Words[0] >>> 0;
      mem[base + 3] = __ksF64Words[1] >>> 0;
    } else {
      mem[base + 2] = 0;
      mem[base + 3] = 0;
    }
    propCount += 1;
  }
  mem[pb] = propCount >>> 0;
  mem[pb + 1] = __ksPureCtorHintKeyId >>> 0;
  mem[pb + 2] = __ksPureCtorHintPlanId >>> 0;
  mem[pb + 3] = __ksPureCtorProbeFirst >>> 0;
  const meta = __ksMetaIdx();
  mem[meta + 4] = 0;
  mem[meta + 9] = 5;
  return v;
}
function __ksConstructPureResult(slot, v, proto, keys, preSlot, preWeak) {
  const immutableProto = __ksPureImmutableProto;
  __ksPureImmutableProto = false;
  __ksPureProto = null;
  __ksPureKeys = null;
  if (
    v === null ||
    typeof v !== "object" ||
    __ksIsProxy(v) ||
    __ksReflectGetProto(v) !== proto ||
    __ksArrIsArray(v) ||
    __ksArrayBufferIsView(v) ||
    __ksV8BoaCache.get(v) !== undefined ||
    __ksOurV8.get(v) !== undefined
  ) {
    return __ksConstructHotResult(v, preSlot, preWeak);
  }
  const pb = __ksPlanBufIndex();
  const mem = getUint32ArrayMemory0();
  if (pb < 0 || pb + 20 >= mem.length) return __ksConstructHotResult(v, preSlot, preWeak);
  const v8Epoch = pb + 174 < mem.length ? mem[pb + 174] >>> 0 : 0;
  const keyIds = v8Epoch !== 0 ? [] : null;
  __ks_v8_mirror_set(preSlot >>> 0, v);
  __ksV8BoaCache.set(v, preWeak);
  let propCount = 0;
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    const kid = __ksBoaKeyIds.get(k);
    if (keyIds !== null) keyIds[i] = kid === undefined ? 0 : kid >>> 0;
    if (kid === undefined) continue;
    const val = v[k];
    let tag = 0;
    if (val === undefined) tag = 0;
    else if (val === null) tag = 1;
    else if (val === false) tag = 2;
    else if (val === true) tag = 3;
    else if (typeof val === "number") tag = 4;
    else continue;
    const base = pb + 4 + propCount * 4;
    mem[base] = kid >>> 0;
    mem[base + 1] = ((7 << 8) | tag) >>> 0;
    if (tag === 4) {
      __ksF64Bits[0] = val;
      mem[base + 2] = __ksF64Words[0] >>> 0;
      mem[base + 3] = __ksF64Words[1] >>> 0;
    } else {
      mem[base + 2] = 0;
      mem[base + 3] = 0;
    }
    propCount += 1;
  }
  let hintKeyId = 0;
  let hintPlanId = 0;
  if (proto !== null && proto !== __ksObjectProto) {
    const hint = __ksDirectCall(__ksWmGet, __ksV8ProtoMethodHint, proto);
    if (hint !== undefined && hint.keyId > 0 && hint.planId > 0) {
      const hk = __ksBoaKeys[hint.keyId];
      if (hk !== undefined) {
        let shadowed = false;
        for (let i = 0; i < keys.length; i++) {
          if (keys[i] === hk) {
            shadowed = true;
            break;
          }
        }
        if (!shadowed) {
          const hpd = __ksReflectGopd(proto, hk);
          if (
            hpd !== undefined &&
            __ksHasOwnFn(hpd, "value") &&
            typeof hpd.value === "function" &&
            __ksDirectCall(__ksWmGet, __ksV8FnPlanId, hpd.value) === hint.planId
          ) {
            hintKeyId = hint.keyId;
            hintPlanId = hint.planId;
          }
        }
      }
    }
  }
  const probeFirst = proto !== null && proto !== __ksObjectProto && hintPlanId === 0 ? 1 : 0;
  mem[pb] = propCount >>> 0;
  mem[pb + 1] = hintKeyId >>> 0;
  mem[pb + 2] = hintPlanId >>> 0;
  mem[pb + 3] = probeFirst;
  if (immutableProto && pb + 174 < mem.length) {
    mem[pb + 173] = __ksCheckV8MathImul();
    const ctor = __ksV8Mirror[slot >>> 0];
    const src = typeof ctor === "function" ? __ksDirectCall(__ksFnToString, ctor) : "";
    const srcLen = typeof src === "string" ? src.length : 0;
    let ascii = srcLen >= 1 && srcLen <= 592;
    for (let i = 0; ascii && i < srcLen; i++) {
      if (__ksStrCharCodeAt(src, i) >= 128) ascii = false;
    }
    if (ascii) {
      mem[pb + 20] = srcLen >>> 0;
      for (let w = 0; w < ((srcLen + 3) >>> 2); w++) {
        const b = w << 2;
        let word = __ksStrCharCodeAt(src, b);
        if (b + 1 < srcLen) word |= __ksStrCharCodeAt(src, b + 1) << 8;
        if (b + 2 < srcLen) word |= __ksStrCharCodeAt(src, b + 2) << 16;
        if (b + 3 < srcLen) word |= __ksStrCharCodeAt(src, b + 3) << 24;
        mem[pb + 21 + w] = word >>> 0;
      }
    } else {
      mem[pb + 20] = 0;
    }
  } else if (pb + 20 < mem.length) {
    mem[pb + 20] = 0;
  }
  if (v8Epoch !== 0) {
    __ksPureCtorSlot = slot >>> 0;
    __ksPureCtorEpoch = v8Epoch;
    __ksPureCtorKeys = keys;
    __ksPureCtorKeyIds = keyIds;
    __ksPureCtorHintKeyId = hintKeyId >>> 0;
    __ksPureCtorHintPlanId = hintPlanId >>> 0;
    __ksPureCtorProbeFirst = probeFirst >>> 0;
  }
  const meta = __ksMetaIdx();
  mem[meta + 4] = 0;
  mem[meta + 9] = 5;
  return v;
}
function __ksConstructHotResult(v, preSlot, preWeak) {
  const meta = __ksMetaIdx();
  getUint32ArrayMemory0()[meta + 4] = 1;
  if (v !== null && typeof v === "object" && __ksLazyLive !== 0) {
    const vh = __ksOurV8.get(v);
    if (vh !== undefined && vh < 0) __ksResolveHandle(v, vh);
  }
  let hot = false;
  if (
    v !== null &&
    typeof v === "object" &&
    !(__ksProxyTrackingActive && __ksTrackedProxies.has(v)) &&
    __ksIntrinsicProtos !== null &&
    __ksIntrinsicProtos.get(v) === undefined &&
    __ksV8BoaCache.get(v) === undefined &&
    __ksOurV8.get(v) === undefined &&
    !__ksArrIsArray(v)
  ) {
    let isPromise = false;
    if (__ksPromiseCtor !== null) {
      try {
        const hasInstance = __ksPromiseCtor[__ksSymbolHasInstance];
        if (hasInstance === __ksFnHasInstance) {
          let proto = __ksReflectGetProto(v);
          if (
            proto !== __ksPromiseProto &&
            proto !== null &&
            proto !== __ksObjectProto
          ) {
            if (!(__ksProxyTrackingActive && __ksIsProxy(proto))) {
              proto = __ksReflectGetProto(proto);
            }
            while (
              proto !== null &&
              proto !== __ksPromiseProto &&
              proto !== __ksObjectProto &&
              !(__ksProxyTrackingActive && __ksIsProxy(proto))
            ) {
              proto = __ksReflectGetProto(proto);
            }
          }
          isPromise =
            proto === __ksPromiseProto ||
            (proto !== null && __ksProxyTrackingActive && __ksIsProxy(proto));
        } else if (typeof hasInstance === "function") {
          isPromise = !!__ksDirectCall(hasInstance, __ksPromiseCtor, v);
        }
      } catch (_) {
        isPromise = false;
      }
    }
    hot = !isPromise;
  }
  if (hot) {
    __ks_v8_mirror_set(preSlot >>> 0, v);
    __ksV8BoaCache.set(v, preWeak);
    if (__ksProxyTrackingActive && !__ksArrayBufferIsView(v)) {
      const pb = __ksPlanBufIndex();
      if (pb >= 0) {
        const firstProto = __ksReflectGetProto(v);
        let safeProto = true;
        let cur = firstProto;
        for (let depth = 0; cur !== null; depth++) {
          if (
            depth >= 32 ||
            (typeof cur !== "object" && typeof cur !== "function") ||
            __ksIsProxy(cur)
          ) {
            safeProto = false;
            break;
          }
          if (cur === __ksObjectProto) {
            if (__ksChainUnsafe.has(__ksObjectProto)) safeProto = false;
            break;
          }
          cur = __ksReflectGetProto(cur);
        }
        if (safeProto) {
          const ownKeys = __ksReflectOwnKeys(v);
          if (ownKeys.length <= 4) {
            const mem = getUint32ArrayMemory0();
            if (pb + 20 < mem.length) {
              let propCount = 0;
              for (let i = 0; i < ownKeys.length; i++) {
                const k = ownKeys[i];
                if (typeof k !== "string") continue;
                const kid = __ksBoaKeyIds.get(k);
                if (kid === undefined) continue;
                const d = __ksReflectGopd(v, k);
                if (d === undefined || !__ksHasOwnFn(d, "value")) continue;
                const val = d.value;
                let tag = 0;
                if (val === undefined) tag = 0;
                else if (val === null) tag = 1;
                else if (val === false) tag = 2;
                else if (val === true) tag = 3;
                else if (typeof val === "number") tag = 4;
                else continue;
                const flags =
                  (d.writable === true ? 1 : 0) |
                  (d.enumerable === true ? 2 : 0) |
                  (d.configurable === true ? 4 : 0);
                const base = pb + 4 + propCount * 4;
                mem[base] = kid >>> 0;
                mem[base + 1] = ((flags << 8) | tag) >>> 0;
                if (tag === 4) {
                  __ksF64Bits[0] = val;
                  mem[base + 2] = __ksF64Words[0] >>> 0;
                  mem[base + 3] = __ksF64Words[1] >>> 0;
                } else {
                  mem[base + 2] = 0;
                  mem[base + 3] = 0;
                }
                propCount += 1;
              }
              let hintKeyId = 0;
              let hintPlanId = 0;
              if (firstProto !== null && firstProto !== __ksObjectProto) {
                const hint = __ksDirectCall(__ksWmGet, __ksV8ProtoMethodHint, firstProto);
                if (hint !== undefined && hint.keyId > 0 && hint.planId > 0) {
                  const hk = __ksBoaKeys[hint.keyId];
                  if (hk !== undefined) {
                    let shadowed = false;
                    for (let i = 0; i < ownKeys.length; i++) {
                      if (ownKeys[i] === hk) {
                        shadowed = true;
                        break;
                      }
                    }
                    if (!shadowed) {
                      const pd = __ksReflectGopd(firstProto, hk);
                      if (
                        pd !== undefined &&
                        __ksHasOwnFn(pd, "value") &&
                        typeof pd.value === "function" &&
                        __ksDirectCall(__ksWmGet, __ksV8FnPlanId, pd.value) === hint.planId
                      ) {
                        hintKeyId = hint.keyId;
                        hintPlanId = hint.planId;
                      }
                    }
                  }
                }
              }
              const probeFirst =
                firstProto !== null && firstProto !== __ksObjectProto && hintPlanId === 0
                  ? 1
                  : 0;
              mem[pb] = propCount >>> 0;
              mem[pb + 1] = hintKeyId >>> 0;
              mem[pb + 2] = hintPlanId >>> 0;
              mem[pb + 3] = probeFirst;
              mem[pb + 20] = 0;
              if (propCount > 0 || hintPlanId !== 0 || probeFirst !== 0) {
                mem[meta + 9] = 4;
                return v;
              }
            }
          }
        }
      }
    }
    const mem = getUint32ArrayMemory0();
    mem[meta + 9] = 1;
    return v;
  }
  const mem = getUint32ArrayMemory0();
  mem[meta + 9] = 0;
  return v;
}
function __ks_v8_materialize_lazy(ctorSlot, count, preSlot, preWeak) {
  ctorSlot = ctorSlot >>> 0;
  count = count >>> 0;
  const ps = preSlot >>> 0;
  const meta = __ksMetaIdx();
  let mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 9] = 0;
  const ctor = __ksV8Mirror[ctorSlot];
  if (typeof ctor !== "function") {
    mem[meta + 9] = 2;
    return undefined;
  }
  const pd = __ksReflectGopd(ctor, "prototype");
  if (
    pd === undefined ||
    !__ksHasOwnFn(pd, "value") ||
    pd.value === null ||
    typeof pd.value !== "object"
  ) {
    mem[meta + 9] = 2;
    return undefined;
  }
  const o = __ksObjectCreate(pd.value);
  const pb = __ksPlanBufIndex();
  if (count > 0 && (pb < 0 || pb + 4 + count * 4 > mem.length)) {
    mem[meta + 9] = 2;
    return undefined;
  }
  for (let i = 0; i < count; i++) {
    const base = pb + 4 + i * 4;
    const kid = mem[base] >>> 0;
    const key = __ksBoaKeys[kid];
    if (typeof key !== "string") {
      mem[meta + 9] = 2;
      return undefined;
    }
    __ksF64Words[0] = mem[base + 2] >>> 0;
    __ksF64Words[1] = mem[base + 3] >>> 0;
    const val = __ksF64Bits[0];
    __ksReflectDefine(o, key, {
      value: val,
      writable: true,
      enumerable: true,
      configurable: true,
    });
  }
  if (ps === __ksPureCtorSlot) __ksPureCtorEpoch = 0;
  __ksV8MirrorGenBump(ps);
  __ksV8Mirror[ps] = o;
  __ksV8MirrorSlots.set(o, ps);
  __ksV8BoaCache.set(o, preWeak);
  mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 9] = 1;
  return o;
}
function __ksDecodeKeyWords(mem, base, length) {
  if (length === 0) return "";
  if (length <= 8) {
    const w0 = mem[base];
    switch (length) {
      case 1: return __ksFromCharCode(w0 & 0xffff);
      case 2: return __ksFromCharCode(w0 & 0xffff, w0 >>> 16);
      case 3: {
        const w1 = mem[base + 1];
        return __ksFromCharCode(w0 & 0xffff, w0 >>> 16, w1 & 0xffff);
      }
      case 4: {
        const w1 = mem[base + 1];
        return __ksFromCharCode(w0 & 0xffff, w0 >>> 16, w1 & 0xffff, w1 >>> 16);
      }
      case 5: {
        const w1 = mem[base + 1];
        const w2 = mem[base + 2];
        return __ksFromCharCode(
          w0 & 0xffff, w0 >>> 16, w1 & 0xffff, w1 >>> 16, w2 & 0xffff,
        );
      }
      case 6: {
        const w1 = mem[base + 1];
        const w2 = mem[base + 2];
        return __ksFromCharCode(
          w0 & 0xffff, w0 >>> 16, w1 & 0xffff, w1 >>> 16, w2 & 0xffff, w2 >>> 16,
        );
      }
      case 7: {
        const w1 = mem[base + 1];
        const w2 = mem[base + 2];
        const w3 = mem[base + 3];
        return __ksFromCharCode(
          w0 & 0xffff, w0 >>> 16, w1 & 0xffff, w1 >>> 16, w2 & 0xffff, w2 >>> 16,
          w3 & 0xffff,
        );
      }
      default: {
        const w1 = mem[base + 1];
        const w2 = mem[base + 2];
        const w3 = mem[base + 3];
        return __ksFromCharCode(
          w0 & 0xffff, w0 >>> 16, w1 & 0xffff, w1 >>> 16, w2 & 0xffff, w2 >>> 16,
          w3 & 0xffff, w3 >>> 16,
        );
      }
    }
  }
  let key = "";
  for (let j = 0; j < length; j++) {
    const word = mem[base + (j >>> 1)];
    key += __ksFromCharCode((word >>> ((j & 1) * 16)) & 65535);
  }
  return key;
}
function __ksHydrateNewObject(handle, idx, count) {
  if (count === 0 || count > 8) return;
  const lease = __ksLeaseEnsure(handle);
  if (lease === null) {
    let mem = getUint32ArrayMemory0();
    for (let i = 0; i < count; i++) {
      const base = idx + 6 + i * 36;
      if (mem[base] !== 7) continue;
      const fnHandle = mem[base + 1] + mem[base + 2] * 4294967296;
      __ksDirectCall(__ksFrRegister, __ksFinalReg, {}, 4503599627370496 + fnHandle);
      mem = getUint32ArrayMemory0();
    }
    return;
  }
  const values = __ksObjectCreate(null);
  let protoMethods = 0;
  let mem = getUint32ArrayMemory0();
  for (let i = 0; i < count; i++) {
    const base = idx + 6 + i * 36;
    const keyWord = mem[base + 3];
    const flag = keyWord & 0xc0000000;
    let key;
    if (flag === 0x80000000) {
      key = __ksIdToStr[(keyWord & 0x3fffffff) >>> 7];
    } else if (flag === 0x40000000) {
      key = __ksBoaKeys[(keyWord & 0x3fffffff) >>> 7];
    }
    if (key === undefined) {
      const length = flag !== 0 ? keyWord & 0x7f : keyWord;
      if (length > 64) return;
      key = __ksDecodeKeyWords(mem, base + 4, length);
    }
    const tag = mem[base];
    let value;
    if (tag === 0) value = undefined;
    else if (tag === 1) value = null;
    else if (tag === 2) value = false;
    else if (tag === 3) value = true;
    else if (tag === 4) {
      __ksF64Words[0] = mem[base + 1];
      __ksF64Words[1] = mem[base + 2];
      value = __ksF64Bits[0];
    } else if (tag === 5) {
      value = __ksIdToStr[mem[base + 1]];
      if (value === undefined) return;
    } else if (tag === 6) {
      const slot = mem[base + 1] + mem[base + 2] * 4294967296;
      value = __ksLeaseProxy(slot);
      if (value === undefined) continue;
      protoMethods += 1;
    } else if (tag === 7) {
      const fnHandle = mem[base + 1] + mem[base + 2] * 4294967296;
      value = __ksProtoMethodWrapper(fnHandle, handle, key);
      protoMethods += 1;
      mem = getUint32ArrayMemory0();
    } else return;
    values[key] = value;
  }
  if (protoMethods !== 0) __ksProtoMethodLeaseCount += protoMethods;
  // Fresh names have no Rust-side V8 key id yet; writes use the normal registration path.
  lease.phOnly = false;
  lease.valsByKey = null;
  lease.descsByKey = null;
  lease.newVals = values;
  __ksBoaLeaseLive = true;
  const meta = __ksMetaIdx();
  getUint32ArrayMemory0()[meta + 5] |= 2 | 4;
}
function __ksV8Ret(r) {
  if (r === r) return r;
  const idx = __ksMetaIdx() + 2;
  const mem = getUint32ArrayMemory0();
  const w0 = mem[idx];
  const tag = w0 & 15;
  switch (tag) {
    case 0:
      return undefined;
    case 1:
      return null;
    case 2:
      return false;
    case 3:
      return true;
    case 4:
      return __ksNaN;
    case 5: {
      const v = __ksV8Mirror[mem[idx + 1]];
      return v === undefined ? ks_bridge_take_ret() : v;
    }
    case 6:
      return __ksBoaSlotTake(w0, mem[idx + 1]);
    case 7:
      return ks_bridge_take_ret();
    case 8:
      throw ks_bridge_take_ret();
    case 9:
      return __ksIdToStr[mem[idx + 1]];
    case 11: {
      const buf = mem[idx + 1] >>> 2;
      const handle = mem[buf] + mem[buf + 1] * 4294967296;
      const slot = mem[buf + 2] + mem[buf + 3] * 4294967296;
      const target = mem[buf + 4] ? [] : {};
      const count = mem[buf + 5];
      __ksTargetHandles.set(target, handle);
      __ksChainUnsafe.add(target);
      const proxy = new __ksProxyCtor(target, __ksSharedHandler);
      __ksOurV8.set(proxy, handle);
      __ksChainUnsafe.add(proxy);
      __ks_v8_boa_slot_set(slot, proxy);
      __ksDirectCall(__ksFrRegister, __ksFinalReg, proxy, slot);
      if (count !== 0) __ksHydrateNewObject(handle, buf, count);
      __ksAttachShellLease(target, handle, proxy);
      return proxy;
    }
    case 12: {
      const buf = mem[idx + 1] >>> 2;
      const handle = mem[buf] + mem[buf + 1] * 4294967296;
      const receiver = mem[buf + 2] + mem[buf + 3] * 4294967296;
      const slot = mem[buf + 4] + mem[buf + 5] * 4294967296;
      const tag = mem[buf + 6];
      const len = mem[buf + 7];
      const name = len === 0 ? "" : __ksCallScalarVal(tag, len);
      const f = __ksBoaMethodWrapper(handle, receiver, name);
      __ks_v8_boa_slot_set(slot, f);
      __ksDirectCall(__ksFrRegister, __ksFinalReg, f, slot);
      return f;
    }
    case 13: {
      const payload = mem[idx + 1];
      const len = payload & 0xffff;
      if (len === 0) return "";
      const tag = (payload >>> 16) & 0xf;
      const internId = payload >>> 20;
      const s = __ksCallScalarVal(tag, len);
      if (internId !== 0) __ks_v8_str_set(internId, s);
      return s;
    }
    default:
      return ks_bridge_take_ret();
  }
}
let __ksHostVal = undefined;
let __ksRecentDirectCall = false;
const __ksNaN = 0 / 0;
function __ks_host_take_val() {
  const v = __ksHostVal;
  __ksHostVal = undefined;
  return v;
}
function __ks_v8_take_and_pin(slot, weakSlot) {
  const v = __ksHostVal;
  __ksHostVal = undefined;
  __ks_v8_mirror_set(slot >>> 0, v);
  __ksV8BoaCache.set(v, weakSlot);
  return v;
}
function __ks_host_clear_val() {
  __ksHostVal = undefined;
}
const __ksThrowTag = 15;
function __ksThrowStash(e) {
  __ksHostVal = e;
  __ksWriteHostMeta(__ksThrowTag, 0);
}
function __ksThrowRet(e) {
  __ksThrowStash(e);
  return __ksNaN;
}
function __ksThrowSet(e) {
  __ksThrowStash(e);
  return 2;
}
function __ksClassifyHostObject(v) {
  if (__ksIntrinsicProtos === null || __ksIntrinsicProtos.get(v) !== undefined) {
    __ksHostVal = v;
    __ksWriteHostMeta(7, 0);
    return __ksNaN;
  }
  const isPromise = __ksPromiseCtor !== null && v instanceof __ksPromiseCtor;
  // The prototype trap can re-enter the bridge and create a wrapper for this value.
  const nestedWeak = __ksV8BoaCache.get(v);
  if (nestedWeak !== undefined) {
    __ksHostVal = v;
    __ksWriteHostMeta(10, nestedWeak);
    return __ksNaN;
  }
  let nestedOur = __ksOurV8.get(v);
  if (nestedOur !== undefined) {
    if (nestedOur < 0) nestedOur = __ksResolveHandle(v, nestedOur);
    __ksHostVal = undefined;
    __ksWriteHostMeta(11, nestedOur);
    return __ksNaN;
  }
  const payload = isPromise ? 1 : __ksArrIsArray(v) ? 3 : 2;
  __ksHostVal = v;
  __ksWriteHostMeta(7, payload);
  return __ksNaN;
}
function __ksPackHostRet(v) {
  __ksHostVal = undefined;
  const t = typeof v;
  if (t === "object") {
    if (v === null) {
      __ksWriteHostMeta(1, 0);
      return __ksNaN;
    }
    const weak = __ksV8BoaCache.get(v);
    if (weak !== undefined) {
      __ksHostVal = v;
      __ksWriteHostMeta(10, weak);
      return __ksNaN;
    }
    let our = __ksOurV8.get(v);
    if (our !== undefined) {
      if (our < 0) our = __ksResolveHandle(v, our);
      __ksWriteHostMeta(11, our);
      return __ksNaN;
    }
    return __ksClassifyHostObject(v);
  }
  if (t === "string") {
    const len = v.length;
    if (len === 0) {
      __ksWriteHostMeta(5, 0x4000);
      return __ksNaN;
    }
    if (v === __ksLastStr) {
      __ksWriteHostMeta(13, __ksLastStrId);
      return __ksNaN;
    }
    const id = __ksStrToId.get(v);
    if (id !== undefined) {
      __ksLastStr = v;
      __ksLastStrId = id;
      __ksWriteHostMeta(13, id);
      return __ksNaN;
    }
    const asciiLen = __ksEncodeAscii(v, 0);
    if (asciiLen !== 0) {
      const newId = __ksMaybeAutoInternV8Str(v);
      if (newId !== 0) {
        __ksLastStr = v;
        __ksLastStrId = newId;
      }
      __ksWriteHostMeta(5, ((newId << 16) | asciiLen) >>> 0);
      return __ksNaN;
    }
    if (len <= 1024 && __ksRefreshStrBuf() && __ksStrBufU16 !== null) {
      const units = __ksStrBufU16;
      for (let i = 0; i < len; i++) units[i] = __ksStrCharCodeAt(v, i);
      const newId = __ksMaybeAutoInternV8Str(v);
      if (newId !== 0) {
        __ksLastStr = v;
        __ksLastStrId = newId;
      }
      const lenFlag = 0x8000 | len;
      __ksWriteHostMeta(5, ((newId << 16) | lenFlag) >>> 0);
      return __ksNaN;
    }
    __ksHostVal = v;
    __ksWriteHostMeta(5, 0);
    return __ksNaN;
  }
  if (t === "undefined") {
    __ksWriteHostMeta(0, 0);
    return __ksNaN;
  }
  if (t === "boolean") {
    __ksWriteHostMeta(v ? 3 : 2, 0);
    return __ksNaN;
  }
  if (t === "number") {
    __ksWriteHostMeta(4, 0);
    return __ksNaN;
  }
  if (t === "function") {
    const fn = __ksV8FnHandles.get(v);
    if (fn !== undefined) {
      __ksHostVal = v;
      __ksWriteHostMeta(12, fn);
      return __ksNaN;
    }
    let our = __ksOurV8.get(v);
    if (our !== undefined) {
      if (our < 0) our = __ksResolveHandle(v, our);
      __ksWriteHostMeta(11, our);
      return __ksNaN;
    }
    __ksHostVal = v;
    __ksWriteHostMeta(6, 0);
    return __ksNaN;
  }
  if (t === "symbol") {
    __ksHostVal = v;
    __ksWriteHostMeta(8, 0);
    return __ksNaN;
  }
  __ksHostVal = v;
  __ksWriteHostMeta(9, 0);
  return __ksNaN;
}
function __ksHostRet(v) {
  if (typeof v === "number" && v === v) {
    __ksHostVal = undefined;
    return v;
  }
  return __ksPackHostRet(v);
}
function __ks_v8_get_id(slot, keyId) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  try {
    return __ksHostRet(__ksV8Mirror[slot][__ksBoaKeys[keyId]]);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_get_id_direct(slot, keyId) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  __ksRecentDirectCall = true;
  try {
    const v = __ksV8Mirror[slot][__ksBoaKeys[keyId]];
    const t = typeof v;
    if (t === "number" && v === v) {
      __ksHostVal = undefined;
      return v;
    }
    if (t === "object" && v !== null) {
      const weak = __ksV8BoaCache.get(v);
      if (weak !== undefined) {
        __ksHostVal = v;
        __ksWriteHostMeta(10, weak);
        return __ksNaN;
      }
      let our = __ksOurV8.get(v);
      if (our !== undefined) {
        if (our < 0) our = __ksResolveHandle(v, our);
        __ksHostVal = undefined;
        __ksWriteHostMeta(11, our);
        return __ksNaN;
      }
      return __ksClassifyHostObject(v);
    }
    if (t === "string") {
      if (v.length === 0) {
        __ksHostVal = undefined;
        __ksWriteHostMeta(5, 0x4000);
        return __ksNaN;
      }
      if (v === __ksLastStr) {
        const id = __ksLastStrId;
        __ksHostVal = undefined;
        if (id <= 1024) {
          const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
          const mem = getUint32ArrayMemory0();
          mem[idx] = 13;
          mem[idx + 1] = id;
          return __ksNaN;
        }
        __ksWriteHostMeta(13, id);
        return __ksNaN;
      }
      const id = __ksStrToId.get(v);
      if (id !== undefined) {
        __ksLastStr = v;
        __ksLastStrId = id;
        __ksHostVal = undefined;
        if (id <= 1024) {
          const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
          const mem = getUint32ArrayMemory0();
          mem[idx] = 13;
          mem[idx + 1] = id;
          return __ksNaN;
        }
        __ksWriteHostMeta(13, id);
        return __ksNaN;
      }
      return __ksPackHostRet(v);
    }
    if (t === "undefined") {
      __ksHostVal = undefined;
      const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
      const mem = getUint32ArrayMemory0();
      mem[idx] = 0;
      mem[idx + 1] = 0;
      return __ksNaN;
    }
    return __ksPackHostRet(v);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
// Rejects untracked objects when proxy tracking is unavailable; never runs traps.
function __ksIsProxy(v) {
  if (!__ksProxyTrackingActive) return true;
  return __ksTrackedProxies.has(v);
}
function __ksCheckV8MathImul() {
  const md = __ksReflectGopd(globalThis, "Math");
  if (md === undefined || !__ksHasOwnFn(md, "value") || md.value !== __ksOrigMath) return 0;
  const id = __ksReflectGopd(__ksOrigMath, "imul");
  return id !== undefined && __ksHasOwnFn(id, "value") && id.value === __ksMathImul ? 1 : 0;
}
function __ksCheckV8StringCtor() {
  const sd = __ksReflectGopd(globalThis, "String");
  return sd !== undefined && __ksHasOwnFn(sd, "value") && sd.value === __ksOrigString ? 1 : 0;
}
function __ksCheckV8TypeError() {
  const td = __ksReflectGopd(globalThis, "TypeError");
  return td !== undefined && __ksHasOwnFn(td, "value") && td.value === __ksOrigTypeError ? 1 : 0;
}
function __ksPlanIsWs(code) {
  return code === 32 || code === 9 || code === 10 || code === 13 || code === 12 || code === 11;
}
function __ksPlanIsIdentStart(code) {
  return (
    (code >= 65 && code <= 90) ||
    (code >= 97 && code <= 122) ||
    code === 95 ||
    code === 36
  );
}
function __ksPlanIsIdentContinue(code) {
  return __ksPlanIsIdentStart(code) || (code >= 48 && code <= 57);
}
function __ksPlanSkipWs(src, pos, len) {
  while (pos < len && __ksPlanIsWs(__ksStrCharCodeAt(src, pos))) pos += 1;
  return pos;
}
function __ksPlanMatchSeq(src, pos, len, text) {
  const n = text.length;
  if (n === 0) return pos;
  if (pos + n > len) return -1;
  for (let i = 0; i < n; i++) {
    if (__ksStrCharCodeAt(src, pos + i) !== __ksStrCharCodeAt(text, i)) return -1;
  }
  return pos + n;
}
function __ksPlanMatchToken(src, len, pos, token) {
  pos = __ksPlanSkipWs(src, pos, len);
  if (pos >= len) return -1;
  const end = __ksPlanMatchSeq(src, pos, len, token);
  if (end < 0) return -1;
  if (__ksPlanIsIdentStart(__ksStrCharCodeAt(token, 0))) {
    if (end < len && __ksPlanIsIdentContinue(__ksStrCharCodeAt(src, end))) return -1;
  }
  return end;
}
function __ksExtractBrandCall(src) {
  if (typeof src !== "string" || src.length === 0) return null;
  const len = src.length;
  let pos = 0;
  while (pos < len && __ksStrCharCodeAt(src, pos) !== 123) pos += 1;
  if (pos + 6 > len) return null;
  pos = __ksPlanSkipWs(src, pos + 1, len);
  if (__ksPlanMatchSeq(src, pos, len, "this.") < 0) return null;
  pos += 5;
  if (pos >= len || !__ksPlanIsIdentStart(__ksStrCharCodeAt(src, pos))) return null;
  const start = pos;
  pos += 1;
  while (pos < len && __ksPlanIsIdentContinue(__ksStrCharCodeAt(src, pos))) pos += 1;
  const name = __ksDirectCall(__ksOrigStrSlice, src, start, pos);
  pos = __ksPlanMatchToken(src, len, pos, "(");
  if (pos < 0) return null;
  pos = __ksPlanMatchToken(src, len, pos, ")");
  if (pos < 0) return null;
  pos = __ksPlanSkipWs(src, pos, len);
  if (pos >= len || __ksStrCharCodeAt(src, pos) !== 59) return null;
  return name;
}
function __ksParseBrandMethodSrc(src, brandName) {
  if (typeof src !== "string" || typeof brandName !== "string" || brandName.length === 0) {
    return null;
  }
  const len = src.length;
  let pos = __ksPlanMatchToken(src, len, 0, brandName);
  if (pos < 0) return null;
  const headTokens = ["(", ")", "{", "if", "(", "!", "(", "this", "instanceof"];
  for (let i = 0; i < headTokens.length; i++) {
    pos = __ksPlanMatchToken(src, len, pos, headTokens[i]);
    if (pos < 0) return null;
  }
  pos = __ksPlanSkipWs(src, pos, len);
  if (pos >= len || !__ksPlanIsIdentStart(__ksStrCharCodeAt(src, pos))) return null;
  const ctorStart = pos;
  pos += 1;
  while (pos < len && __ksPlanIsIdentContinue(__ksStrCharCodeAt(src, pos))) pos += 1;
  const ctorName = __ksDirectCall(__ksOrigStrSlice, src, ctorStart, pos);
  const tailTokens = [")", ")", "throw", "new", "TypeError", "("];
  for (let i = 0; i < tailTokens.length; i++) {
    pos = __ksPlanMatchToken(src, len, pos, tailTokens[i]);
    if (pos < 0) return null;
  }
  pos = __ksPlanSkipWs(src, pos, len);
  if (pos >= len) return null;
  const quote = __ksStrCharCodeAt(src, pos);
  if (quote !== 34 && quote !== 39) return null;
  pos += 1;
  let closed = false;
  while (pos < len) {
    const ch = __ksStrCharCodeAt(src, pos);
    if (ch === 92) {
      pos += 2;
      if (pos > len) return null;
      continue;
    }
    if (ch === 10 || ch === 13) return null;
    pos += 1;
    if (ch === quote) {
      closed = true;
      break;
    }
  }
  if (!closed) return null;
  const closeTokens = [")", ";", "}"];
  for (let i = 0; i < closeTokens.length; i++) {
    pos = __ksPlanMatchToken(src, len, pos, closeTokens[i]);
    if (pos < 0) return null;
  }
  pos = __ksPlanSkipWs(src, pos, len);
  if (pos < len && __ksStrCharCodeAt(src, pos) === 59) pos += 1;
  pos = __ksPlanSkipWs(src, pos, len);
  return pos === len ? ctorName : null;
}
function __ksBrandSrcInClass(ctorSrc, brandSrc) {
  const len = ctorSrc.length;
  const blen = brandSrc.length;
  if (blen === 0 || blen > len) return false;
  const first = __ksStrCharCodeAt(brandSrc, 0);
  let i = 0;
  while (i < len) {
    const c = __ksStrCharCodeAt(ctorSrc, i);
    if (c === 47) {
      const n = i + 1 < len ? __ksStrCharCodeAt(ctorSrc, i + 1) : 0;
      if (n === 47) {
        i += 2;
        while (i < len) {
          const ch = __ksStrCharCodeAt(ctorSrc, i);
          if (ch === 10 || ch === 13) break;
          i += 1;
        }
        continue;
      }
      if (n === 42) {
        i += 2;
        while (i + 1 < len) {
          if (
            __ksStrCharCodeAt(ctorSrc, i) === 42 &&
            __ksStrCharCodeAt(ctorSrc, i + 1) === 47
          ) {
            i += 2;
            break;
          }
          i += 1;
        }
        continue;
      }
    }
    if (c === 39 || c === 34 || c === 96) {
      i += 1;
      while (i < len) {
        const ch = __ksStrCharCodeAt(ctorSrc, i);
        if (ch === 92) {
          i += 2;
          continue;
        }
        i += 1;
        if (ch === c) break;
      }
      continue;
    }
    if (c === first && i + blen <= len) {
      let match = true;
      for (let j = 1; j < blen; j++) {
        if (__ksStrCharCodeAt(ctorSrc, i + j) !== __ksStrCharCodeAt(brandSrc, j)) {
          match = false;
          break;
        }
      }
      if (match) return true;
    }
    i += 1;
  }
  return false;
}
function __ksCtorSrcMatchesBrand(ctorSrc, ctorName, brandSrc) {
  const len = ctorSrc.length;
  const head = __ksPlanMatchSeq(ctorSrc, 0, len, "class ");
  if (head < 0) return false;
  const end = __ksPlanMatchSeq(ctorSrc, head, len, ctorName);
  if (end < 0 || end >= len) return false;
  const next = __ksStrCharCodeAt(ctorSrc, end);
  let ok = __ksPlanIsWs(next) || next === 123;
  if (!ok && __ksPlanMatchSeq(ctorSrc, end, len, "extends") >= 0) {
    const after = end + 7;
    ok = after >= len || !__ksPlanIsIdentContinue(__ksStrCharCodeAt(ctorSrc, after));
  }
  if (!ok) return false;
  return __ksBrandSrcInClass(ctorSrc, brandSrc);
}
function __ksCheckProtoBrand(obj, ownerProto, brandName) {
  if (obj === null || (typeof obj !== "object" && typeof obj !== "function")) return 0;
  if (ownerProto === null || ownerProto === undefined) return 0;
  if (__ksIsProxy(obj) || __ksIsProxy(ownerProto)) return 0;
  if (__ksReflectGetProto(obj) !== ownerProto) return 0;
  if (typeof brandName !== "string" || brandName.length === 0) return 0;
  if (__ksReflectGopd(obj, brandName) !== undefined) return 0;
  const bd = __ksReflectGopd(ownerProto, brandName);
  if (bd === undefined || !__ksHasOwnFn(bd, "value") || typeof bd.value !== "function") return 0;
  if (__ksIsProxy(bd.value) || __ksReflectGetProto(bd.value) !== __ksFnProto) return 0;
  const cd = __ksReflectGopd(ownerProto, "constructor");
  if (cd === undefined || !__ksHasOwnFn(cd, "value") || typeof cd.value !== "function") return 0;
  if (__ksIsProxy(cd.value) || __ksReflectGetProto(cd.value) !== __ksFnProto) return 0;
  const ctor = cd.value;
  if (__ksReflectGopd(ctor, __ksSymHasInstance) !== undefined) return 0;
  const hid = __ksReflectGopd(__ksFnProto, __ksSymHasInstance);
  if (hid === undefined || !__ksHasOwnFn(hid, "value") || hid.value !== __ksOrigHasInstance) {
    return 0;
  }
  const pd = __ksReflectGopd(ctor, "prototype");
  if (
    pd === undefined ||
    !__ksHasOwnFn(pd, "value") ||
    pd.value !== ownerProto ||
    pd.writable !== false ||
    pd.configurable !== false
  ) {
    return 0;
  }
  if (__ksCheckV8TypeError() !== 1) return 0;
  let inner = __ksDirectCall(__ksWmGet, __ksBrandPairOk, bd.value);
  if (inner !== undefined && __ksDirectCall(__ksWmGet, inner, ctor) === brandName) return 1;
  let brandSrc;
  let ctorSrc;
  try {
    brandSrc = __ksDirectCall(__ksFnToString, bd.value);
    ctorSrc = __ksDirectCall(__ksFnToString, ctor);
  } catch (e) {
    return 0;
  }
  const ctorName = __ksParseBrandMethodSrc(brandSrc, brandName);
  if (ctorName === null || !__ksCtorSrcMatchesBrand(ctorSrc, ctorName, brandSrc)) return 0;
  if (inner === undefined) {
    inner = new __ksWeakMapCtor();
    __ksDirectCall(__ksWmSet, __ksBrandPairOk, bd.value, inner);
  }
  __ksDirectCall(__ksWmSet, inner, ctor, brandName);
  return 1;
}
function __ksRefreshV8PlanIntrinsicBits(pb, brandOk) {
  if (pb < 0) return;
  const mem = getUint32ArrayMemory0();
  if (pb + 173 >= mem.length) return;
  const sd = __ksReflectGopd(__ksStringProto, "slice");
  const sliceOk =
    sd !== undefined && __ksHasOwnFn(sd, "value") && sd.value === __ksOrigStrSlice ? 1 : 0;
  const bits =
    sliceOk |
    (__ksCheckV8StringCtor() << 1) |
    (__ksCheckV8TypeError() << 2) |
    ((brandOk ? 1 : 0) << 3);
  mem[pb + 172] = bits >>> 0;
}
function __ksSetV8PlanFlagBit(pb, bit, value) {
  const mem = getUint32ArrayMemory0();
  if (pb < 0 || pb + 172 >= mem.length) return;
  const mask = 1 << bit;
  const old = mem[pb + 172] >>> 0;
  mem[pb + 172] = (value ? old | mask : old & ~mask) >>> 0;
}
function __ksV8PlanBrandOk(planId, obj, cur, firstProto) {
  const brandName = __ksV8PlanBrandById[planId];
  if (brandName === null || brandName === undefined) return 2;
  if (firstProto === undefined || cur !== firstProto) return 0;
  return __ksCheckProtoBrand(obj, cur, brandName) === 1 ? 1 : 0;
}
function __ks_v8_probe_fn_plan(slot, keyId, mode) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  mode = mode >>> 0;
  const obj = __ksV8Mirror[slot];
  if (
    obj === undefined ||
    obj === null ||
    (typeof obj !== "object" && typeof obj !== "function")
  ) {
    return 0;
  }
  if (__ksIsProxy(obj)) return 0;
  const key = __ksBoaKeys[keyId];
  if (key === undefined) return 0;
  let cur = obj;
  let firstProto = undefined;
  let d = undefined;
  for (let depth = 0; depth < 8 && cur !== null; depth++) {
    if (__ksIsProxy(cur)) return 0;
    if (depth === 1) firstProto = cur;
    d = __ksReflectGopd(cur, key);
    if (d !== undefined) break;
    cur = __ksReflectGetProto(cur);
  }
  if (d === undefined) return 0;
  const hop1 = mode === 0 && cur !== obj && cur === firstProto;
  let fn;
  if (mode === 0) {
    if (!__ksHasOwnFn(d, "value") || typeof d.value !== "function") return 0;
    fn = d.value;
  } else if (mode === 1) {
    if (__ksHasOwnFn(d, "value") || typeof d.get !== "function") return 0;
    fn = d.get;
  } else if (mode === 2) {
    if (__ksHasOwnFn(d, "value") || typeof d.set !== "function") return 0;
    fn = d.set;
  } else {
    return 0;
  }
  const pb = __ksPlanBufIndex();
  if (pb >= 0) {
    const mem = getUint32ArrayMemory0();
    if (pb + 173 < mem.length) {
      __ksRefreshV8PlanIntrinsicBits(pb, 0);
      mem[pb + 173] = __ksCheckV8MathImul();
    }
  }
  const cached = __ksDirectCall(__ksWmGet, __ksV8FnPlanId, fn);
  if (cached !== undefined) {
    const brand = cached > 0 ? __ksV8PlanBrandOk(cached, obj, cur, firstProto) : 2;
    if (brand === 0) {
      __ksRefreshV8PlanIntrinsicBits(pb, 0);
      return 0;
    }
    if (pb >= 0) __ksRefreshV8PlanIntrinsicBits(pb, brand === 1 ? 1 : 0);
    if (hop1 && brand !== 1 && cached > 0) {
      __ksPureCtorEpoch = 0;
      __ksDirectCall(__ksWmSet, __ksV8ProtoMethodHint, cur, {
        keyId,
        planId: cached | 0,
      });
    }
    return cached | 0;
  }
  if (__ksIsProxy(fn) || __ksReflectGetProto(fn) !== __ksFnProto) {
    __ksDirectCall(__ksWmSet, __ksV8FnPlanId, fn, 0);
    return 0;
  }
  let src;
  try {
    src = __ksDirectCall(__ksFnToString, fn);
  } catch (e) {
    __ksDirectCall(__ksWmSet, __ksV8FnPlanId, fn, 0);
    return 0;
  }
  if (typeof src !== "string" || src.length === 0 || src.length > 512) {
    __ksDirectCall(__ksWmSet, __ksV8FnPlanId, fn, 0);
    return 0;
  }
  const bySrc = __ksV8FnPlanBySrc.get(src);
  if (bySrc !== undefined) {
    const brand = bySrc > 0 ? __ksV8PlanBrandOk(bySrc, obj, cur, firstProto) : 2;
    if (brand === 0) {
      __ksRefreshV8PlanIntrinsicBits(pb, 0);
      return 0;
    }
    if (pb >= 0) __ksRefreshV8PlanIntrinsicBits(pb, brand === 1 ? 1 : 0);
    __ksDirectCall(__ksWmSet, __ksV8FnPlanId, fn, bySrc);
    if (hop1 && brand !== 1 && bySrc > 0) {
      __ksPureCtorEpoch = 0;
      __ksDirectCall(__ksWmSet, __ksV8ProtoMethodHint, cur, { keyId, planId: bySrc });
    }
    return bySrc;
  }
  if (__ksV8PlanSeq >= 255) return 0;
  const brandName = __ksExtractBrandCall(src);
  if (brandName !== null) {
    if (firstProto === undefined || cur !== firstProto) {
      __ksRefreshV8PlanIntrinsicBits(pb, 0);
      return 0;
    }
    if (__ksCheckProtoBrand(obj, cur, brandName) !== 1) {
      __ksRefreshV8PlanIntrinsicBits(pb, 0);
      return 0;
    }
  }
  let flag = __ksEncodeAscii(src, 0);
  if (flag === 0) {
    if (!__ksRefreshStrBuf() || __ksStrBufU16 === null) return 0;
    const units = __ksStrBufU16;
    for (let i = 0; i < src.length; i++) units[i] = __ksStrCharCodeAt(src, i);
    flag = 0x8000 | src.length;
  }
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  getUint32ArrayMemory0()[metaIdx + 4] = flag >>> 0;
  const id = ++__ksV8PlanSeq;
  __ksV8PlanBrandById[id] = brandName;
  if (pb >= 0) __ksRefreshV8PlanIntrinsicBits(pb, brandName !== null ? 1 : 0);
  __ksDirectCall(__ksWmSet, __ksV8FnPlanId, fn, id);
  __ksV8FnPlanBySrc.set(src, id);
  if (hop1 && brandName === null) {
    __ksPureCtorEpoch = 0;
    __ksDirectCall(__ksWmSet, __ksV8ProtoMethodHint, cur, { keyId, planId: id });
  }
  return -id;
}
function __ks_v8_revalidate_slot(slot) {
  slot = slot >>> 0;
  const pb = __ksPlanBufIndex();
  if (pb < 0) return 0;
  const mem = getUint32ArrayMemory0();
  if (pb + 173 >= mem.length) return 0;
  const rawBind = mem[pb] >>> 0;
  const needSlice = (rawBind & 0x100) !== 0;
  const needMathImul = (rawBind & 0x200) !== 0;
  const needStringCtor = (rawBind & 0x400) !== 0;
  const needBrand = (rawBind & 0x800) !== 0;
  const bindCount = rawBind & 0xff;
  const propCount = mem[pb + 1] >>> 0;
  if (bindCount < 2 || bindCount > 8 || propCount > 4) return 0;
  if (needSlice) {
    const sd = __ksReflectGopd(__ksStringProto, "slice");
    const sliceOk =
      sd !== undefined && __ksHasOwnFn(sd, "value") && sd.value === __ksOrigStrSlice ? 1 : 0;
    __ksSetV8PlanFlagBit(pb, 0, sliceOk);
  }
  if (needMathImul) {
    mem[pb + 173] = __ksCheckV8MathImul();
  }
  if (needStringCtor) {
    __ksSetV8PlanFlagBit(pb, 1, __ksCheckV8StringCtor());
  }
  if (!needBrand) {
    __ksSetV8PlanFlagBit(pb, 3, 0);
  }
  const obj = __ksV8Mirror[slot];
  if (
    obj === undefined ||
    obj === null ||
    (typeof obj !== "object" && typeof obj !== "function")
  ) {
    return 0;
  }
  if (__ksIsProxy(obj)) return 0;
  let proto = __ksReflectGetProto(obj);
  if (needBrand) {
    const typeOk = __ksCheckV8TypeError();
    __ksSetV8PlanFlagBit(pb, 2, typeOk);
    const brandKeyId = mem[pb + 46] >>> 0;
    const brandName = __ksBoaKeys[brandKeyId];
    const brandOk =
      typeOk === 1 &&
      brandName !== undefined &&
      __ksCheckProtoBrand(obj, proto, brandName) === 1
        ? 1
        : 0;
    __ksSetV8PlanFlagBit(pb, 3, brandOk);
    if (brandOk === 0) return 0;
  }
  if (proto !== null) {
    if (proto === __ksObjectProto) {
      if (__ksChainUnsafe.has(__ksObjectProto)) return 0;
    } else {
      for (let depth = 0; proto !== null; depth++) {
        if (depth >= 32) return 0;
        if (typeof proto !== "object" && typeof proto !== "function") return 0;
        if (__ksIsProxy(proto)) return 0;
        proto = __ksReflectGetProto(proto);
      }
    }
  }
  let mask = 0;
  let lastKeyId = -1;
  let lastDesc = undefined;
  for (let i = 0; i < bindCount; i++) {
    const base = pb + 2 + i * 3;
    const keyId = mem[base] >>> 0;
    const mode = mem[base + 1] >>> 0;
    const planId = mem[base + 2] >>> 0;
    if (planId === 0) continue;
    const key = __ksBoaKeys[keyId];
    if (key === undefined) continue;
    let d;
    if (keyId === lastKeyId) {
      d = lastDesc;
    } else {
      let cur = obj;
      d = undefined;
      for (let depth = 0; depth < 8 && cur !== null; depth++) {
        d = __ksReflectGopd(cur, key);
        if (d !== undefined) break;
        cur = __ksReflectGetProto(cur);
      }
      lastKeyId = keyId;
      lastDesc = d;
    }
    if (d === undefined) continue;
    let fn;
    if (mode === 0) {
      if (!__ksHasOwnFn(d, "value") || typeof d.value !== "function") continue;
      fn = d.value;
    } else if (mode === 1) {
      if (__ksHasOwnFn(d, "value") || typeof d.get !== "function") continue;
      fn = d.get;
    } else if (mode === 2) {
      if (__ksHasOwnFn(d, "value") || typeof d.set !== "function") continue;
      fn = d.set;
    } else {
      continue;
    }
    const cached = __ksDirectCall(__ksWmGet, __ksV8FnPlanId, fn);
    if (cached === planId) mask |= 1 << i;
  }
  for (let j = 0; j < propCount; j++) {
    const keyId = mem[pb + 26 + j] >>> 0;
    const key = __ksBoaKeys[keyId];
    if (key === undefined) continue;
    const d = __ksReflectGopd(obj, key);
    if (d === undefined || !__ksHasOwnFn(d, "value")) continue;
    const val = d.value;
    let tag;
    let lo = 0;
    let hi = 0;
    let aux = 0;
    if (val === undefined) tag = 0;
    else if (val === null) tag = 1;
    else if (val === false) tag = 2;
    else if (val === true) tag = 3;
    else if (typeof val === "number") {
      tag = 4;
      __ksF64Bits[0] = val;
      lo = __ksF64Words[0] >>> 0;
      hi = __ksF64Words[1] >>> 0;
    } else if (typeof val === "string") {
      const sid = __ksStrToId.get(val);
      if (sid === undefined) continue;
      tag = 5;
      lo = sid >>> 0;
    } else if (typeof val === "object" && __ksLeaseableObjValue(val)) {
      const weak = __ksV8BoaCache.get(val);
      const childSlot = __ksV8MirrorSlots.get(val);
      if (!__ksNumberIsSafeInteger(weak) || weak <= 0 || childSlot === undefined) continue;
      tag = 6;
      lo = weak >>> 0;
      hi = ((weak - lo) / 4294967296) >>> 0;
      aux = childSlot >>> 0;
    } else continue;
    const flags =
      (d.writable === true ? 1 : 0) |
      (d.enumerable === true ? 2 : 0) |
      (d.configurable === true ? 4 : 0);
    const out = pb + 30 + j * 4;
    mem[out] = ((flags << 8) | tag) >>> 0;
    mem[out + 1] = lo;
    mem[out + 2] = hi;
    mem[out + 3] = aux;
    mask |= 1 << (8 + j);
  }
  return mask >>> 0;
}
// Zero-probe scalar/string dirty writeback for up to 24 own writable data leases.
function __ksFlushDirtyBatchInner(count) {
  count = count >>> 0;
  const pb = __ksPlanBufIndex();
  if (pb < 0) return 0;
  const mem = getUint32ArrayMemory0();
  if (count > 24 || pb + count * 5 > mem.length) return 0;
  try {
    let ok = 1;
    let strReady = false;
    for (let i = 0; i < count; i++) {
      const base = pb + i * 5;
      const slot = mem[base] >>> 0;
      const keyId = mem[base + 1] >>> 0;
      const tag = mem[base + 2] >>> 0;
      const lo = mem[base + 3] >>> 0;
      const hi = mem[base + 4] >>> 0;
      let val;
      if (tag === 0) val = undefined;
      else if (tag === 1) val = null;
      else if (tag === 2) val = false;
      else if (tag === 3) val = true;
      else if (tag === 4) {
        __ksF64Words[0] = lo;
        __ksF64Words[1] = hi;
        val = __ksF64Bits[0];
      } else if (tag === 5) {
        val = __ksIdToStr[lo];
      } else if (tag === 8) {
        if (!strReady) {
          if (!__ksRefreshStrBuf()) {
            ok = 0;
            continue;
          }
          strReady = true;
        }
        const len = hi & 0x7fff;
        const utf16Valid = (hi & 0x10000) !== 0;
        const utf16Raw = (hi & 0x8000) !== 0;
        val =
          utf16Valid || utf16Raw
            ? __ksDecodeUtf16(lo, len, utf16Valid)
            : __ksDecodeAscii(lo, len);
      } else {
        ok = 0;
        continue;
      }
      if (!__ksReflectSet(__ksV8Mirror[slot], __ksBoaKeys[keyId], val)) ok = 0;
    }
    return ok;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ks_v8_flush_dirty_batch(count) {
  return __ksFlushDirtyBatchInner(count);
}
// Flushes packed dirty scalar writes, then reads in the same crossing.
function __ks_v8_get_id_direct_flush(slot, keyId, dirtyCount) {
  __ksFlushDirtyBatchInner(dirtyCount);
  __ksHostVal = undefined;
  return __ks_v8_get_id_direct(slot, keyId);
}
function __ks_v8_get_idx(slot, idx) {
  slot = slot >>> 0;
  idx = idx >>> 0;
  try {
    const v = __ksV8Mirror[slot][idx];
    const t = typeof v;
    if (t === "number" && v === v) {
      __ksHostVal = undefined;
      return v;
    }
    if (t === "object" && v !== null) {
      const weak = __ksV8BoaCache.get(v);
      if (weak !== undefined) {
        __ksHostVal = v;
        __ksWriteHostMeta(10, weak);
        return __ksNaN;
      }
      let our = __ksOurV8.get(v);
      if (our !== undefined) {
        if (our < 0) our = __ksResolveHandle(v, our);
        __ksHostVal = undefined;
        __ksWriteHostMeta(11, our);
        return __ksNaN;
      }
      return __ksClassifyHostObject(v);
    }
    return __ksPackHostRet(v);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ksSetVal(tag, num) {
  switch (tag) {
    case 0:
      return undefined;
    case 1:
      return null;
    case 2:
      return false;
    case 3:
      return true;
    case 4:
      return num;
    case 12:
      return __ksLeaseProxy(num);
    case 13:
      return __ksV8Mirror[num];
    case 15:
      return __ksIdToStr[num];
    default:
      return undefined;
  }
}
function __ks_v8_set_idx(slot, idx, tag, num) {
  slot = slot >>> 0;
  idx = idx >>> 0;
  tag = tag >>> 0;
  __ksHostVal = undefined;
  try {
    const obj = __ksV8Mirror[slot];
    const val = __ksSetVal(tag, num);
    if (__ksArrayBufferIsView(obj) && idx < obj.length && obj.buffer.byteLength !== 0) {
      const proto = __ksReflectGetProto(obj);
      if (proto !== __ksBigInt64Proto && proto !== __ksBigUint64Proto) {
        obj[idx] = val;
        return 1;
      }
    }
    return __ksReflectSet(obj, idx, val) ? 1 : 0;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ksV8ChainMayRunJS(obj) {
  if (!__ksProxyTrackingActive) return true;
  let cur = obj;
  for (let i = 0; i < 32; i++) {
    if (cur === null || (typeof cur !== "object" && typeof cur !== "function")) return false;
    if (__ksChainUnsafe.has(cur)) return true;
    cur = __ksReflectGetProto(cur);
  }
  return true;
}
const __ksSetExtraOwnData = 8;
const __ksSetExtraWritable = 16;
const __ksSetExtraEnumerable = 32;
const __ksSetExtraConfigurable = 64;
// Bit 1 reports setMayRun, bit 2 extensible, bits 8..64 cache own descriptor attrs.
function __ksV8SetProbe(obj, key) {
  if (!__ksProxyTrackingActive) return 1;
  if (obj === null) return 1;
  if (typeof obj !== "object" && typeof obj !== "function") return 1;
  if (obj !== __ksObjectProto && __ksChainUnsafe.has(obj)) return 1;
  let extOk =
    typeof obj === "object" &&
    !__ksArrayBufferIsView(obj) &&
    !__ksArrIsArray(obj) &&
    __ksReflectIsExtensible(obj);
  const own = __ksReflectGopd(obj, key);
  let attrs = 0;
  let mayRun = false;
  let setDone = false;
  if (own !== undefined) {
    setDone = true;
    if (__ksHasOwnFn(own, "value")) {
      attrs =
        __ksSetExtraOwnData |
        (own.writable === true ? __ksSetExtraWritable : 0) |
        (own.enumerable === true ? __ksSetExtraEnumerable : 0) |
        (own.configurable === true ? __ksSetExtraConfigurable : 0);
    } else {
      mayRun = true;
    }
  } else {
    attrs =
      __ksSetExtraOwnData |
      __ksSetExtraWritable |
      __ksSetExtraEnumerable |
      __ksSetExtraConfigurable;
  }
  let reachedNull = false;
  let stopped = false;
  if (!setDone || extOk) {
    let cur = __ksReflectGetProto(obj);
    let nodeCount = 1;
    let i = 1;
    if (cur === null) reachedNull = true;
    while (cur !== null && i < 32) {
      if (typeof cur !== "object" && typeof cur !== "function") {
        if (!setDone) {
          attrs = 0;
          mayRun = true;
          setDone = true;
        }
        extOk = false;
        stopped = true;
        break;
      }
      if (cur !== __ksObjectProto && __ksChainUnsafe.has(cur)) {
        if (!setDone) {
          attrs = 0;
          mayRun = true;
          setDone = true;
        }
        extOk = false;
        stopped = true;
        break;
      }
      if (extOk) {
        nodeCount += 1;
        if (nodeCount > 15) extOk = false;
      }
      if (!setDone) {
        const d = __ksReflectGopd(cur, key);
        if (d !== undefined) {
          if (!__ksHasOwnFn(d, "value")) {
            attrs = 0;
            mayRun = true;
          }
          setDone = true;
        }
      }
      if (setDone && !extOk) {
        stopped = true;
        break;
      }
      cur = __ksReflectGetProto(cur);
      i += 1;
      if (cur === null) reachedNull = true;
    }
    if (!reachedNull && !stopped) {
      if (!setDone) {
        attrs = 0;
        mayRun = true;
        setDone = true;
      }
      extOk = false;
    }
  }
  const ext = extOk && reachedNull;
  return (mayRun ? 1 : 0) | attrs | (ext ? 2 : 0);
}
function __ksV8SafeExtensible(obj) {
  return (__ksV8SetProbe(obj, undefined) & 2) !== 0;
}
function __ks_v8_instanceof(lhsSlot, rhsSlot) {
  lhsSlot = lhsSlot >>> 0;
  rhsSlot = rhsSlot >>> 0;
  try {
    const lhs = __ksV8Mirror[lhsSlot];
    const rhs = __ksV8Mirror[rhsSlot];
    let ran = 1;
    if (
      typeof rhs === "function" &&
      !__ksChainUnsafe.has(rhs) &&
      __ksReflectGetProto(rhs) === __ksFnProto &&
      __ksReflectGopd(rhs, __ksSymbolHasInstance) === undefined &&
      !__ksV8ChainMayRunJS(lhs)
    ) {
      const fhi = __ksReflectGopd(__ksFnProto, __ksSymbolHasInstance);
      const pd = __ksReflectGopd(rhs, "prototype");
      if (
        fhi !== undefined &&
        fhi.value === __ksFnHasInstance &&
        pd !== undefined &&
        __ksHasOwnFn(pd, "value")
      ) {
        ran = 0;
      }
    }
    const res = lhs instanceof rhs ? 1 : 0;
    const meta = __ksMetaIdx();
    getUint32ArrayMemory0()[meta + 4] = ran;
    return res;
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_has_id(slot, keyId) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  try {
    const obj = __ksV8Mirror[slot];
    const ran = __ksV8ChainMayRunJS(obj);
    const res = __ksReflectHas(obj, __ksBoaKeys[keyId]) ? 1 : 0;
    const meta = __ksMetaIdx();
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = ran ? 1 : 0;
    return res;
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_del_id(slot, keyId) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  try {
    const obj = __ksV8Mirror[slot];
    const key = __ksBoaKeys[keyId];
    __ksHintClear(slot, keyId);
    const ran = __ksV8ChainMayRunJS(obj);
    const res = __ksReflectDelete(obj, key) ? 1 : 0;
    const meta = __ksMetaIdx();
    let extra = 0;
    if (!ran && res === 1) {
      if (__ksReflectHas(obj, key)) extra |= 1;
      if (__ksV8SafeExtensible(obj)) extra |= 2;
      if (obj !== null && (typeof obj === "object" || typeof obj === "function") &&
          __ksV8ProtoObjs.has(obj)) extra |= 4;
    }
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = ran ? 1 : 0;
    mem[meta + 8] = extra;
    return res;
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_get_proto(slot) {
  slot = slot >>> 0;
  try {
    const obj = __ksV8Mirror[slot];
    const ran = __ksV8ChainMayRunJS(obj);
    if (obj === null || (typeof obj !== "object" && typeof obj !== "function")) {
      __ksHostVal = undefined;
      __ksWriteHostMeta(0, 0);
      const meta = __ksMetaIdx();
      const mem = getUint32ArrayMemory0();
      mem[meta + 4] = ran ? 1 : 0;
      mem[meta + 8] = 0;
      return __ksNaN;
    }
    const proto = __ksReflectGetProto(obj);
    if (proto !== null && (typeof proto === "object" || typeof proto === "function")) {
      __ksV8ProtoObjs.add(proto);
    }
    __ksHostVal = proto === null ? undefined : proto;
    __ksWriteHostMeta(proto === null ? 1 : 9, 0);
    const meta = __ksMetaIdx();
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = ran ? 1 : 0;
    mem[meta + 8] = 0;
    return __ksNaN;
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_set_id(slot, keyId, tag, num) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tag = tag >>> 0;
  __ksHostVal = undefined;
  try {
    const obj = __ksV8Mirror[slot];
    const key = __ksBoaKeys[keyId];
    const hint = __ksHintGet(slot, keyId);
    const probe = hint !== undefined && (hint & 0x80) !== 0 ? 1 : __ksV8SetProbe(obj, key);
    const ran = (probe & 1) !== 0;
    const ok = __ksReflectSet(obj, key, __ksSetVal(tag, num));
    if (!ran) __ksHintClear(slot, keyId);
    const meta = __ksMetaIdx();
    let extra = 0;
    if (!ran && ok) {
      extra = probe;
      if (obj !== null && (typeof obj === "object" || typeof obj === "function") &&
          __ksV8ProtoObjs.has(obj)) extra |= 4;
    }
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = ran ? 1 : 0;
    mem[meta + 8] = extra;
    return ok ? 1 : 0;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ks_v8_set_id_direct(slot, keyId, tag, num) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tag = tag >>> 0;
  __ksRecentDirectCall = true;
  __ksHostVal = undefined;
  try {
    const value =
      tag === 4 ? num : tag === 15 ? __ksIdToStr[num] : __ksSetVal(tag, num);
    const ok = __ksReflectSet(__ksV8Mirror[slot], __ksBoaKeys[keyId], value) ? 1 : 0;
    const meta = __ksMetaIdx();
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = 1;
    mem[meta + 8] = 0;
    return ok;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ksSetStringDirect(slot, keyId, value) {
  __ksHostVal = undefined;
  try {
    const ok = __ksReflectSet(
      __ksV8Mirror[slot >>> 0],
      __ksBoaKeys[keyId >>> 0],
      value,
    ) ? 1 : 0;
    const meta = __ksMetaIdx();
    const mem = getUint32ArrayMemory0();
    mem[meta + 4] = 1;
    mem[meta + 8] = 0;
    return ok;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ks_v8_set_id_str_buf_direct(slot, keyId, lenFlag) {
  if (!__ksRefreshStrBuf()) {
    return __ksThrowSet(new TypeError("missing bridge string buffer"));
  }
  const internId = lenFlag >>> 17;
  const len = lenFlag & 0x7fff;
  const utf16Valid = (lenFlag & 0x10000) !== 0;
  const utf16Raw = (lenFlag & 0x8000) !== 0;
  const value =
    utf16Valid || utf16Raw
      ? __ksDecodeUtf16(2048, len, utf16Valid)
      : __ksDecodeAscii(2048, len);
  if (internId !== 0) __ks_v8_str_set(internId, value);
  return __ksSetStringDirect(slot, keyId, value);
}
function __ksSetString(slot, keyId, value) {
  __ksHostVal = undefined;
  try {
    const s = slot >>> 0;
    const k = keyId >>> 0;
    const obj = __ksV8Mirror[s];
    const key = __ksBoaKeys[k];
    const hint = __ksHintGet(s, k);
    const probe = hint !== undefined && (hint & 0x80) !== 0 ? 1 : __ksV8SetProbe(obj, key);
    const ran = (probe & 1) !== 0;
    const ok = __ksReflectSet(obj, key, value);
    if (!ran) __ksHintClear(s, k);
    const idx = __ksMetaIdx();
    let extra = 0;
    if (!ran && ok) {
      extra = probe;
      if (obj !== null && (typeof obj === "object" || typeof obj === "function") &&
          __ksV8ProtoObjs.has(obj)) extra |= 4;
    }
    const mem = getUint32ArrayMemory0();
    mem[idx + 4] = ran ? 1 : 0;
    mem[idx + 8] = extra;
    return (ok ? 0 : 2) + (ran ? 1 : 0);
  } catch (e) {
    __ksThrowStash(e);
    const idx = __ksMetaIdx();
    const mem = getUint32ArrayMemory0();
    mem[idx + 4] = 1;
    mem[idx + 8] = 0;
    return __ksNaN;
  }
}
function __ks_v8_set_id_str_id(slot, keyId, strId) {
  return __ksSetString(slot, keyId, __ksIdToStr[strId >>> 0]);
}
function __ks_v8_set_id_str_buf(slot, keyId, lenFlag) {
  if (!__ksRefreshStrBuf()) {
    return __ksThrowRet(new TypeError("missing bridge string buffer"));
  }
  const internId = lenFlag >>> 17;
  const len = lenFlag & 0x7fff;
  const utf16Valid = (lenFlag & 0x10000) !== 0;
  const utf16Raw = (lenFlag & 0x8000) !== 0;
  let value;
  if (utf16Valid || utf16Raw) {
    value = __ksDecodeUtf16(2048, len, utf16Valid);
  } else {
    value = __ksDecodeAscii(2048, len);
  }
  if (internId !== 0) __ks_v8_str_set(internId, value);
  return __ksSetString(slot, keyId, value);
}
function __ks_v8_set_idx_val(slot, idx, val) {
  __ksHostVal = undefined;
  try {
    return __ksReflectSet(__ksV8Mirror[slot], idx, val) ? 1 : 0;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ks_v8_set_id_val(slot, keyId, val) {
  __ksHostVal = undefined;
  try {
    const ok = __ksReflectSet(__ksV8Mirror[slot], __ksBoaKeys[keyId], val) ? 1 : 0;
    __ksHintClear(slot, keyId);
    return ok;
  } catch (e) {
    return __ksThrowSet(e);
  }
}
function __ksCallVal(tag, num, v8) {
  switch (tag) {
    case 0:
      return undefined;
    case 1:
      return null;
    case 2:
      return false;
    case 3:
      return true;
    case 4:
      return num;
    case 12:
      return __ksLeaseProxy(num);
    case 13:
      return __ksV8Mirror[num];
    case 15:
      return __ksIdToStr[num];
    default:
      return v8;
  }
}
function __ksCallScalarVal(tag, num) {
  switch (tag) {
    case 0:
      return undefined;
    case 1:
      return null;
    case 2:
      return false;
    case 3:
      return true;
    case 4:
      return num;
    case 9:
    case 10:
    case 11: {
      if (!__ksRefreshStrBuf()) throw new TypeError("missing bridge string buffer");
      const packed = num >>> 0;
      const internId = num >= 4294967296 ? ((num - packed) / 4294967296) | 0 : 0;
      const offset = packed >>> 16;
      const len = packed & 0xffff;
      const s = tag === 10 ? __ksDecodeAscii(offset, len) : __ksDecodeUtf16(offset, len, tag === 9);
      if (internId !== 0) __ks_v8_str_set(internId, s);
      return s;
    }
    case 12:
      return __ksLeaseProxy(num);
    case 13:
      return __ksV8Mirror[num];
    case 15:
      return __ksIdToStr[num];
    default:
      return undefined;
  }
}
function __ksSlotMiss() {
  __ksHostVal = undefined;
  __ksWriteHostMeta(14, 0x5a170001);
  return __ksNaN;
}
function __ks_v8_call0(fnSlot, tags, thisNum, thisV8) {
  try {
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
    return __ksCalled(__ksDirectCall(fn, thisArg));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call1(fnSlot, tags, thisNum, thisV8, a0Num, a0V8) {
  try {
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
    const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call2(fnSlot, tags, thisNum, thisV8, a0Num, a0V8, a1Num, a1V8) {
  try {
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
    const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
    const arg1 = __ksCallVal((tags >> 8) & 15, a1Num, a1V8);
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0, arg1));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call3(fnSlot, tags, thisNum, thisV8, a0Num, a0V8, a1Num, a1V8, a2Num, a2V8) {
  try {
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
    const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
    const arg1 = __ksCallVal((tags >> 8) & 15, a1Num, a1V8);
    const arg2 = __ksCallVal((tags >> 12) & 15, a2Num, a2V8);
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0, arg1, arg2));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s0(fnSlot, tags, thisNum) {
  fnSlot = fnSlot >>> 0;
  tags = tags >>> 0;
  try {
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallScalarVal(tags & 15, thisNum);
    if ((tags & 15) === 12 && thisArg === undefined) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(fn, thisArg));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s1(fnSlot, tags, thisNum, a0Num) {
  fnSlot = fnSlot >>> 0;
  tags = tags >>> 0;
  try {
    __ksMaybeApplyPrehydrate();
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallScalarVal(tags & 15, thisNum);
    const arg0 = __ksCallScalarVal((tags >> 4) & 15, a0Num);
    if (((tags & 15) === 12 && thisArg === undefined) ||
        (((tags >> 4) & 15) === 12 && arg0 === undefined)) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s2(fnSlot, tags, thisNum, a0Num, a1Num) {
  fnSlot = fnSlot >>> 0;
  tags = tags >>> 0;
  try {
    __ksMaybeApplyPrehydrate();
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallScalarVal(tags & 15, thisNum);
    const arg0 = __ksCallScalarVal((tags >> 4) & 15, a0Num);
    const arg1 = __ksCallScalarVal((tags >> 8) & 15, a1Num);
    if (((tags & 15) === 12 && thisArg === undefined) ||
        (((tags >> 4) & 15) === 12 && arg0 === undefined) ||
        (((tags >> 8) & 15) === 12 && arg1 === undefined)) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0, arg1));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s3(fnSlot, tags, thisNum, a0Num, a1Num, a2Num) {
  fnSlot = fnSlot >>> 0;
  tags = tags >>> 0;
  try {
    __ksMaybeApplyPrehydrate();
    const fn = __ksV8Mirror[fnSlot];
    const thisArg = __ksCallScalarVal(tags & 15, thisNum);
    const arg0 = __ksCallScalarVal((tags >> 4) & 15, a0Num);
    const arg1 = __ksCallScalarVal((tags >> 8) & 15, a1Num);
    const arg2 = __ksCallScalarVal((tags >> 12) & 15, a2Num);
    if (((tags & 15) === 12 && thisArg === undefined) ||
        (((tags >> 4) & 15) === 12 && arg0 === undefined) ||
        (((tags >> 8) & 15) === 12 && arg1 === undefined) ||
        (((tags >> 12) & 15) === 12 && arg2 === undefined)) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(fn, thisArg, arg0, arg1, arg2));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s4(slot, tags, t, n0, n1, n2, n3) {
  try {
    __ksMaybeApplyPrehydrate();
    const v = __ksCallScalarVal(tags & 15, t);
    const a = __ksCallScalarVal((tags >>> 4) & 15, n0);
    const b = __ksCallScalarVal((tags >>> 8) & 15, n1);
    const c = __ksCallScalarVal((tags >>> 12) & 15, n2);
    const d = __ksCallScalarVal((tags >>> 16) & 15, n3);
    if (((tags & 15) === 12 && v === undefined) ||
        (((tags >>> 4) & 15) === 12 && a === undefined) ||
        (((tags >>> 8) & 15) === 12 && b === undefined) ||
        (((tags >>> 12) & 15) === 12 && c === undefined) ||
        (((tags >>> 16) & 15) === 12 && d === undefined)) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(__ksV8Mirror[slot >>> 0], v, a, b, c, d));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_s5(slot, tags, t, n0, n1, n2, n3, n4) {
  try {
    __ksMaybeApplyPrehydrate();
    const v = __ksCallScalarVal(tags & 15, t);
    const a = __ksCallScalarVal((tags >>> 4) & 15, n0);
    const b = __ksCallScalarVal((tags >>> 8) & 15, n1);
    const c = __ksCallScalarVal((tags >>> 12) & 15, n2);
    const d = __ksCallScalarVal((tags >>> 16) & 15, n3);
    const e = __ksCallScalarVal((tags >>> 20) & 15, n4);
    if (((tags & 15) === 12 && v === undefined) ||
        (((tags >>> 4) & 15) === 12 && a === undefined) ||
        (((tags >>> 8) & 15) === 12 && b === undefined) ||
        (((tags >>> 12) & 15) === 12 && c === undefined) ||
        (((tags >>> 16) & 15) === 12 && d === undefined) ||
        (((tags >>> 20) & 15) === 12 && e === undefined)) return __ksSlotMiss();
    return __ksCalled(__ksDirectCall(__ksV8Mirror[slot >>> 0], v, a, b, c, d, e));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ksConstructMiss(preSlot) {
  if (preSlot === undefined) return __ksSlotMiss();
  const mem = getUint32ArrayMemory0();
  const meta = __ksMetaIdx();
  mem[meta + 4] = 1;
  mem[meta + 9] = 3;
  return undefined;
}
function __ksConstructThrew(e, preSlot) {
  if (preSlot === undefined) return __ksThrowRet(e);
  const mem = getUint32ArrayMemory0();
  const meta = __ksMetaIdx();
  mem[meta + 4] = 1;
  mem[meta + 9] = 2;
  return e;
}
function __ksConstructDone(v, preSlot, preWeak) {
  if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
  if (preSlot === undefined) return __ksHostRet(v);
  return __ksConstructHotResult(v, preSlot, preWeak);
}
function __ks_v8_construct_s0(slot, preSlot, preWeak) {
  try {
    const s = slot >>> 0;
    const ctor = __ksV8Mirror[s];
    if (preSlot === undefined) return __ksConstructDone(new ctor(), preSlot, preWeak);
    const pb = __ksPlanBufIndex();
    const mem = getUint32ArrayMemory0();
    if (
      s === __ksPureCtorSlot &&
      __ksPureCtorEpoch !== 0 &&
      pb >= 0 &&
      pb + 174 < mem.length &&
      (mem[pb + 174] >>> 0) === __ksPureCtorEpoch
    ) {
      const v = new ctor();
      if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
      return __ksConstructPureCached(s, v, preSlot, preWeak);
    }
    const isPure = __ksCheckPureCtor(ctor);
    const pureProto = isPure ? __ksPureProto : null;
    const pureKeys = isPure ? __ksPureKeys : null;
    __ksPureProto = null;
    __ksPureKeys = null;
    const v = new ctor();
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (isPure) return __ksConstructPureResult(s, v, pureProto, pureKeys, preSlot, preWeak);
    return __ksConstructHotResult(v, preSlot, preWeak);
  } catch (e) {
    return __ksConstructThrew(e, preSlot);
  }
}
function __ks_v8_construct_s1(slot, tags, n0, preSlot, preWeak) {
  if ((tags & 15) === 4) {
    try {
      const s = slot >>> 0;
      const ctor = __ksV8Mirror[s];
      if (preSlot !== undefined) {
        const pb = __ksPlanBufIndex();
        const mem = getUint32ArrayMemory0();
        if (
          s === __ksPureCtorSlot &&
          __ksPureCtorEpoch !== 0 &&
          pb >= 0 &&
          pb + 174 < mem.length &&
          (mem[pb + 174] >>> 0) === __ksPureCtorEpoch
        ) {
          return __ksConstructPureCached(s, new ctor(n0), preSlot, preWeak);
        }
      }
      const isPure = preSlot === undefined ? false : __ksCheckPureCtor(ctor);
      const pureProto = isPure ? __ksPureProto : null;
      const pureKeys = isPure ? __ksPureKeys : null;
      __ksPureProto = null;
      __ksPureKeys = null;
      const v = new ctor(n0);
      if (preSlot === undefined) return __ksHostRet(v);
      if (isPure) return __ksConstructPureResult(s, v, pureProto, pureKeys, preSlot, preWeak);
      return __ksConstructHotResult(v, preSlot, preWeak);
    } catch (e) {
      return __ksConstructThrew(e, preSlot);
    }
  }
  try {
    const t0 = tags & 15;
    if (t0 === 12) __ksMaybeApplyPrehydrate();
    const a = __ksCallScalarVal(t0, n0);
    if (t0 === 12 && a === undefined) return __ksConstructMiss(preSlot);
    const ctor = __ksV8Mirror[slot >>> 0];
    return __ksConstructDone(new ctor(a), preSlot, preWeak);
  } catch (e) {
    return __ksConstructThrew(e, preSlot);
  }
}
function __ks_v8_construct_s2(slot, tags, n0, n1, preSlot, preWeak) {
  if (tags === 68) {
    try {
      const s = slot >>> 0;
      const ctor = __ksV8Mirror[s];
      if (preSlot !== undefined) {
        const pb = __ksPlanBufIndex();
        const mem = getUint32ArrayMemory0();
        if (
          s === __ksPureCtorSlot &&
          __ksPureCtorEpoch !== 0 &&
          pb >= 0 &&
          pb + 174 < mem.length &&
          (mem[pb + 174] >>> 0) === __ksPureCtorEpoch
        ) {
          return __ksConstructPureCached(s, new ctor(n0, n1), preSlot, preWeak);
        }
      }
      const isPure = preSlot === undefined ? false : __ksCheckPureCtor(ctor);
      const pureProto = isPure ? __ksPureProto : null;
      const pureKeys = isPure ? __ksPureKeys : null;
      __ksPureProto = null;
      __ksPureKeys = null;
      const v = new ctor(n0, n1);
      if (preSlot === undefined) return __ksHostRet(v);
      if (isPure) return __ksConstructPureResult(s, v, pureProto, pureKeys, preSlot, preWeak);
      return __ksConstructHotResult(v, preSlot, preWeak);
    } catch (e) {
      return __ksConstructThrew(e, preSlot);
    }
  }
  try {
    const t0 = tags & 15;
    const t1 = (tags >>> 4) & 15;
    if (t0 === 12 || t1 === 12) __ksMaybeApplyPrehydrate();
    const a = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
    const b = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
    if ((t0 === 12 && a === undefined) || (t1 === 12 && b === undefined)) {
      return __ksConstructMiss(preSlot);
    }
    const ctor = __ksV8Mirror[slot >>> 0];
    return __ksConstructDone(new ctor(a, b), preSlot, preWeak);
  } catch (e) {
    return __ksConstructThrew(e, preSlot);
  }
}
function __ks_v8_construct_s3(slot, tags, n0, n1, n2, preSlot, preWeak) {
  if (tags === 1092) {
    try {
      const s = slot >>> 0;
      const ctor = __ksV8Mirror[s];
      if (preSlot !== undefined) {
        const pb = __ksPlanBufIndex();
        const mem = getUint32ArrayMemory0();
        if (
          s === __ksPureCtorSlot &&
          __ksPureCtorEpoch !== 0 &&
          pb >= 0 &&
          pb + 174 < mem.length &&
          (mem[pb + 174] >>> 0) === __ksPureCtorEpoch
        ) {
          return __ksConstructPureCached(s, new ctor(n0, n1, n2), preSlot, preWeak);
        }
      }
      const isPure = preSlot === undefined ? false : __ksCheckPureCtor(ctor);
      const pureProto = isPure ? __ksPureProto : null;
      const pureKeys = isPure ? __ksPureKeys : null;
      __ksPureProto = null;
      __ksPureKeys = null;
      const v = new ctor(n0, n1, n2);
      if (preSlot === undefined) return __ksHostRet(v);
      if (isPure) return __ksConstructPureResult(s, v, pureProto, pureKeys, preSlot, preWeak);
      return __ksConstructHotResult(v, preSlot, preWeak);
    } catch (e) {
      return __ksConstructThrew(e, preSlot);
    }
  }
  try {
    const t0 = tags & 15;
    const t1 = (tags >>> 4) & 15;
    const t2 = (tags >>> 8) & 15;
    if (t0 === 12 || t1 === 12 || t2 === 12) __ksMaybeApplyPrehydrate();
    const a = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
    const b = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
    const c = t2 === 4 ? n2 : __ksCallScalarVal(t2, n2);
    if (
      (t0 === 12 && a === undefined) ||
      (t1 === 12 && b === undefined) ||
      (t2 === 12 && c === undefined)
    ) {
      return __ksConstructMiss(preSlot);
    }
    const ctor = __ksV8Mirror[slot >>> 0];
    return __ksConstructDone(new ctor(a, b, c), preSlot, preWeak);
  } catch (e) {
    return __ksConstructThrew(e, preSlot);
  }
}
function __ks_v8_call_method0(slot, keyId) {
  __ksRecentDirectCall = true;
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  try {
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method1(slot, keyId, t0, n0, v0) {
  __ksRecentDirectCall = true;
  try {
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    return __ksCalled(__ksDirectCall(fn, obj, __ksCallVal(t0, n0, v0)));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method2(slot, keyId, t0, n0, v0, t1, n1, v1) {
  __ksRecentDirectCall = true;
  try {
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    return __ksCalled(__ksDirectCall(fn, obj, __ksCallVal(t0, n0, v0), __ksCallVal(t1, n1, v1)));
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method3(slot, keyId, t0, n0, v0, t1, n1, v1, t2, n2, v2) {
  __ksRecentDirectCall = true;
  try {
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    return __ksCalled(
      __ksDirectCall(
        fn,
        obj,
        __ksCallVal(t0, n0, v0),
        __ksCallVal(t1, n1, v1),
        __ksCallVal(t2, n2, v2),
      ),
    );
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method_s1(slot, keyId, t0, n0) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  t0 = t0 >>> 0;
  __ksRecentDirectCall = true;
  try {
    if (t0 === 4 || t0 === 15) {
      const obj = __ksV8Mirror[slot];
      const fn = obj[__ksBoaKeys[keyId]];
      if (typeof fn !== "function") {
        __ksHostVal = undefined;
        __ksWriteHostMeta(14, 0);
        return __ksNaN;
      }
      const arg0 = t0 === 4 ? n0 : __ksIdToStr[n0 >>> 0];
      const r = __ksDirectCall(fn, obj, arg0);
      if (typeof r === "number" && r === r) {
        __ksHostVal = undefined;
        return r;
      }
      if (typeof r === "string") {
        if (r.length === 0) {
          __ksHostVal = undefined;
          __ksWriteHostMeta(5, 0x4000);
          return __ksNaN;
        }
        if (r === __ksLastStr) {
          const id = __ksLastStrId;
          __ksHostVal = undefined;
          if (id <= 1024) {
            const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
            const mem = getUint32ArrayMemory0();
            mem[idx] = 13;
            mem[idx + 1] = id;
            return __ksNaN;
          }
          __ksWriteHostMeta(13, id);
          return __ksNaN;
        }
        const id = __ksStrToId.get(r);
        if (id !== undefined) {
          __ksLastStr = r;
          __ksLastStrId = id;
          __ksHostVal = undefined;
          if (id <= 1024) {
            const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
            const mem = getUint32ArrayMemory0();
            mem[idx] = 13;
            mem[idx + 1] = id;
            return __ksNaN;
          }
          __ksWriteHostMeta(13, id);
          return __ksNaN;
        }
      }
      if (r === undefined) {
        __ksHostVal = undefined;
        const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
        const mem = getUint32ArrayMemory0();
        mem[idx] = 0;
        mem[idx + 1] = 0;
        return __ksNaN;
      }
      return __ksHostRet(r);
    }
    if (t0 === 12) __ksMaybeApplyPrehydrate();
    const arg0 = __ksCallScalarVal(t0, n0);
    if (t0 === 12 && arg0 === undefined) return __ksSlotMiss();
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj, arg0);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    if (r === undefined) {
      __ksHostVal = undefined;
      const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
      const mem = getUint32ArrayMemory0();
      mem[idx] = 0;
      mem[idx + 1] = 0;
      return __ksNaN;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method_s2(slot, keyId, tags, n0, n1) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tags = tags >>> 0;
  __ksRecentDirectCall = true;
  try {
    if (tags === 68 || tags === 79 || tags === 255) {
      const obj = __ksV8Mirror[slot];
      const fn = obj[__ksBoaKeys[keyId]];
      if (typeof fn !== "function") {
        __ksHostVal = undefined;
        __ksWriteHostMeta(14, 0);
        return __ksNaN;
      }
      const arg0 = tags === 68 ? n0 : __ksIdToStr[n0 >>> 0];
      const arg1 = tags === 255 ? __ksIdToStr[n1 >>> 0] : n1;
      const r = __ksDirectCall(fn, obj, arg0, arg1);
      if (typeof r === "number" && r === r) {
        __ksHostVal = undefined;
        return r;
      }
      if (typeof r === "string") {
        if (r.length !== 0) {
          if (r === __ksLastStr) {
            const id = __ksLastStrId;
            __ksHostVal = undefined;
            if (id <= 1024) {
              const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
              const mem = getUint32ArrayMemory0();
              mem[idx] = 13;
              mem[idx + 1] = id;
              return __ksNaN;
            }
            __ksWriteHostMeta(13, id);
            return __ksNaN;
          }
          const id = __ksStrToId.get(r);
          if (id !== undefined) {
            __ksLastStr = r;
            __ksLastStrId = id;
            __ksHostVal = undefined;
            if (id <= 1024) {
              const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
              const mem = getUint32ArrayMemory0();
              mem[idx] = 13;
              mem[idx + 1] = id;
              return __ksNaN;
            }
            __ksWriteHostMeta(13, id);
            return __ksNaN;
          }
        }
      }
      if (r === undefined) {
        __ksHostVal = undefined;
        const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
        const mem = getUint32ArrayMemory0();
        mem[idx] = 0;
        mem[idx + 1] = 0;
        return __ksNaN;
      }
      return __ksHostRet(r);
    }
    let arg0;
    let arg1;
    if (tags === 204) {
      __ksMaybeApplyPrehydrate();
      arg0 = __ksLeaseProxy(n0);
      if (arg0 === undefined) return __ksSlotMiss();
      arg1 = __ksLeaseProxy(n1);
      if (arg1 === undefined) return __ksSlotMiss();
    } else {
      const t0 = tags & 15;
      const t1 = (tags >> 4) & 15;
      if (t0 === 12 || t1 === 12) __ksMaybeApplyPrehydrate();
      arg0 = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
      arg1 = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
      if ((t0 === 12 && arg0 === undefined) || (t1 === 12 && arg1 === undefined)) {
        return __ksSlotMiss();
      }
    }
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj, arg0, arg1);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    if (r === undefined) {
      __ksHostVal = undefined;
      const idx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
      const mem = getUint32ArrayMemory0();
      mem[idx] = 0;
      mem[idx + 1] = 0;
      return __ksNaN;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method_s3(slot, keyId, tags, n0, n1, n2) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tags = tags >>> 0;
  __ksRecentDirectCall = true;
  try {
    if (tags === 1092 || tags === 3908) {
      const obj = __ksV8Mirror[slot];
      const fn = obj[__ksBoaKeys[keyId]];
      if (typeof fn !== "function") {
        __ksHostVal = undefined;
        __ksWriteHostMeta(14, 0);
        return __ksNaN;
      }
      const arg2 = tags === 1092 ? n2 : __ksIdToStr[n2 >>> 0];
      const r = __ksDirectCall(fn, obj, n0, n1, arg2);
      if (typeof r === "number" && r === r) {
        __ksHostVal = undefined;
        return r;
      }
      return __ksHostRet(r);
    }
    let arg0;
    let arg1;
    let arg2;
    const t0 = tags & 15;
    const t1 = (tags >> 4) & 15;
    const t2 = (tags >> 8) & 15;
    if (t0 === 4 && t1 === 4 && t2 !== 12) {
      arg0 = n0;
      arg1 = n1;
      arg2 = t2 === 4 ? n2 : __ksCallScalarVal(t2, n2);
    } else {
      if (t0 === 12 || t1 === 12 || t2 === 12) __ksMaybeApplyPrehydrate();
      arg0 = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
      arg1 = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
      arg2 = t2 === 4 ? n2 : __ksCallScalarVal(t2, n2);
      if (
        (t0 === 12 && arg0 === undefined) ||
        (t1 === 12 && arg1 === undefined) ||
        (t2 === 12 && arg2 === undefined)
      ) {
        return __ksSlotMiss();
      }
    }
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj, arg0, arg1, arg2);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method_s4(slot, keyId, tags, n0, n1, n2, n3) {
  __ksRecentDirectCall = true;
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tags = tags >>> 0;
  try {
    let a;
    let b;
    let c;
    let d;
    if (tags === 17476) {
      a = n0;
      b = n1;
      c = n2;
      d = n3;
    } else {
      const t0 = tags & 15;
      const t1 = (tags >>> 4) & 15;
      const t2 = (tags >>> 8) & 15;
      const t3 = (tags >>> 12) & 15;
      if (t0 === 12 || t1 === 12 || t2 === 12 || t3 === 12) __ksMaybeApplyPrehydrate();
      a = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
      b = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
      c = t2 === 4 ? n2 : __ksCallScalarVal(t2, n2);
      d = t3 === 4 ? n3 : __ksCallScalarVal(t3, n3);
      if (
        (t0 === 12 && a === undefined) ||
        (t1 === 12 && b === undefined) ||
        (t2 === 12 && c === undefined) ||
        (t3 === 12 && d === undefined)
      ) {
        return __ksSlotMiss();
      }
    }
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj, a, b, c, d);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_call_method_s5(slot, keyId, tags, n0, n1, n2, n3, n4) {
  __ksRecentDirectCall = true;
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  tags = tags >>> 0;
  try {
    let a;
    let b;
    let c;
    let d;
    let e;
    if (tags === 279620) {
      a = n0;
      b = n1;
      c = n2;
      d = n3;
      e = n4;
    } else {
      const t0 = tags & 15;
      const t1 = (tags >>> 4) & 15;
      const t2 = (tags >>> 8) & 15;
      const t3 = (tags >>> 12) & 15;
      const t4 = (tags >>> 16) & 15;
      if (t0 === 12 || t1 === 12 || t2 === 12 || t3 === 12 || t4 === 12) {
        __ksMaybeApplyPrehydrate();
      }
      a = t0 === 4 ? n0 : __ksCallScalarVal(t0, n0);
      b = t1 === 4 ? n1 : __ksCallScalarVal(t1, n1);
      c = t2 === 4 ? n2 : __ksCallScalarVal(t2, n2);
      d = t3 === 4 ? n3 : __ksCallScalarVal(t3, n3);
      e = t4 === 4 ? n4 : __ksCallScalarVal(t4, n4);
      if (
        (t0 === 12 && a === undefined) ||
        (t1 === 12 && b === undefined) ||
        (t2 === 12 && c === undefined) ||
        (t3 === 12 && d === undefined) ||
        (t4 === 12 && e === undefined)
      ) {
        return __ksSlotMiss();
      }
    }
    const obj = __ksV8Mirror[slot];
    const fn = obj[__ksBoaKeys[keyId]];
    if (typeof fn !== "function") {
      __ksHostVal = undefined;
      __ksWriteHostMeta(14, 0);
      return __ksNaN;
    }
    const r = __ksDirectCall(fn, obj, a, b, c, d, e);
    if (__ksPrehydratePendingHandle !== 0) __ksPrehydrateFinalize();
    if (typeof r === "number" && r === r) {
      __ksHostVal = undefined;
      return r;
    }
    return __ksHostRet(r);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
const __ksKeyIds = __ksPrivMapNew();
const __ksKeyIdObj = __ksObjectCreate(null);
let __ksKeyNext = 1;
const __ksKeyMax = 2048;
const __ksKeyCacheKeys = [null, null];
const __ksKeyCacheVals = [0, 0];
let __ksKeyCacheNext = 0;
function __ksInternKey(k) {
  if (typeof k !== "string") return 0;
  if (k === __ksKeyCacheKeys[0]) return __ksKeyCacheVals[0];
  if (k === __ksKeyCacheKeys[1]) return __ksKeyCacheVals[1];
  const hit = __ksKeyIdObj[k];
  if (hit !== undefined) {
    __ksKeyCacheKeys[__ksKeyCacheNext] = k;
    __ksKeyCacheVals[__ksKeyCacheNext] = hit;
    __ksKeyCacheNext ^= 1;
    return hit;
  }
  if (__ksKeyNext <= __ksKeyMax) {
    const id = __ksKeyNext++;
    __ksKeyIdObj[k] = id;
    __ksKeyIds.set(k, id);
    return id | 0x80000000;
  }
  return 0;
}
function __ksBridgeHandle(target, isFn) {
  if (isFn) {
    const h = __ksOurV8.get(target);
    if (h !== undefined) return h;
  }
  return __ksTargetHandles.get(target);
}
function __ksBridgeInherited(recv, handle) {
  if (recv === undefined) return false;
  if (recv === null || (typeof recv !== "object" && typeof recv !== "function")) return true;
  return __ksOurV8.get(recv) !== handle;
}
function __ksBridgeTrapGet(target, key, recv) {
  const sl = target[__ksShellLease];
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    typeof key === "string" &&
    (target[__ksShellSelf] === recv || recv === undefined) &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    if (sl.idxKind !== 0) {
      const idx = __ksSmallIdxObj[key];
      if (idx !== undefined && idx < sl.idxLen) {
        if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
          __ksPrehydratePendingRead = 1;
        }
        return sl.idxBuf[idx];
      }
    } else if (sl.newVals === null) {
      const vbk = sl.valsByKey;
      if (vbk !== null) {
        const v = vbk[key];
        if (v !== undefined) {
          if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
            __ksPrehydratePendingRead = 1;
          }
          return v;
        }
      }
      if (sl.flags !== null && (key.length !== 29 || key !== "__ks_boa_handle_unwrap_7f2a__")) {
        const fastKeyId = __ksKeyIdObj[key];
        if (fastKeyId !== undefined) {
          const fl = sl.flags[fastKeyId];
          const kind = fl & 3;
          if (kind === 1) {
            const v = sl.vals[fastKeyId];
            if (v !== undefined) {
              if (sl.valsByKey === null) sl.valsByKey = __ksObjectCreate(null);
              sl.valsByKey[key] = v;
            }
            if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
              __ksPrehydratePendingRead = 1;
            }
            return v;
          }
          if (kind === 2) {
            const m = __ksLeaseProxy(sl.vals[fastKeyId]);
            if (m !== undefined) {
              if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
                __ksPrehydratePendingRead = 1;
              }
              return m;
            }
          }
          if (kind === 0 && (fl & 128) !== 0 && sl.accGet !== null) {
            const accPlan = sl.accGet[fastKeyId];
            if (typeof accPlan === "object" && accPlan !== null) {
              const pr = __ksRunSmallPlan(
                accPlan,
                sl.handle,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                0,
                sl.epoch,
              );
              if (pr !== __ksPlanBail) {
                if (
                  __ksPrehydratePendingHandle !== 0 &&
                  __ksPrehydratePendingHandle === sl.handle
                ) {
                  __ksPrehydratePendingRead = 1;
                }
                if (__ksPrehydrateColdCount !== 0) __ksPrehydrateSlowRead(sl.handle);
                return pr;
              }
              if (__ksPlanShouldRetry(accPlan)) __ksReflectDelete(sl.accGet, fastKeyId);
            }
          }
        }
      }
    }
  }
  let isFn;
  let handle;
  let lease;
  let inherited;
  let isStrKey;
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    typeof key === "string" &&
    (key.length !== 29 || key !== "__ks_boa_handle_unwrap_7f2a__") &&
    (recv === undefined || target[__ksShellSelf] === recv)
  ) {
    isFn = false;
    handle = sl.handle;
    inherited = false;
    lease = sl;
    isStrKey = true;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    if (handle === undefined) return undefined;
    if (key === "__ks_boa_handle_unwrap_7f2a__") return handle;
    inherited = __ksBridgeInherited(recv, handle);
    isStrKey = typeof key === "string";
    lease = undefined;
    if (!inherited) {
      lease = __ksLeaseForHandle(handle);
      if (
        !isFn &&
        lease !== undefined &&
        recv !== undefined &&
        (sl === undefined || sl.gen !== __ksLeaseMapGen) &&
        __ksReflectIsExtensible(target)
      ) {
        __ksAttachShellLease(target, handle, recv);
      }
    }
  }
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  let leaseEpoch = -1;
  let indexFallback = false;
  if (!inherited) {
    if (isStrKey) {
      if (!isFn && lease !== undefined) {
        const curEpoch = __ksRefreshEpochView()[metaIdx + 6];
        leaseEpoch = curEpoch;
        if (lease.epoch === curEpoch) {
          if (lease.idxKind !== 0) {
            const idx = __ksSmallIdxObj[key];
            if (idx !== undefined) {
              if (idx < lease.idxLen) {
                if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
                return lease.idxBuf[idx];
              }
              if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
              indexFallback = true;
            }
          }
          if (lease.newVals !== null) {
            const nv = lease.newVals[key];
            if (nv !== undefined || key in lease.newVals) {
              if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
              return nv;
            }
          }
          if (!indexFallback && lease.flags !== null &&
              (key.length > 3 || key < "0" || key >= ":")) {
            const keyId = __ksKeyIdObj[key];
            if (keyId !== undefined) {
              const fl = lease.flags[keyId];
              const kind = fl & 3;
              if (kind === 1) {
                if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
                return lease.vals[keyId];
              }
              if (kind === 2) {
                const m = __ksLeaseProxy(lease.vals[keyId]);
                if (m !== undefined) {
                  if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
                  return m;
                }
              }
              if (kind === 0 && (fl & 128) !== 0) {
                if (lease.accGet !== null) {
                  const accPlan = lease.accGet[keyId];
                  if (typeof accPlan === "object" && accPlan !== null) {
                    const pr = __ksRunSmallPlan(
                      accPlan,
                      handle,
                      undefined,
                      undefined,
                      undefined,
                      undefined,
                      undefined,
                      0,
                      curEpoch,
                    );
                    if (pr !== __ksPlanBail) {
                      if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
                      if (__ksPrehydrateColdCount !== 0) __ksPrehydrateSlowRead(handle);
                      return pr;
                    }
                    if (__ksPlanShouldRetry(accPlan)) {
                      __ksReflectDelete(lease.accGet, keyId);
                    }
                  }
                }
                if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
                const r = __ksShimGetId(handle, keyId);
                const mem = __ksRefreshEpochView();
                const leaseFlags = mem[metaIdx + 4];
                if ((leaseFlags & 1024) !== 0) {
                  if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
                  if ((leaseFlags & 32) !== 0 && r === r) {
                    if (__ksPrehydrateColdCount !== 0) __ksPrehydrateSlowRead(handle);
                    __ksTryExportAccPlan(lease, handle, keyId, 0, leaseFlags);
                    return r;
                  }
                  if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) {
                    if (r !== r && (mem[metaIdx + 2] & 15) === 11) {
                      const value = __ksV8Ret(r);
                      __ksPrehydrateSlowRead(handle);
                      __ksFlushBoaLeases();
                      return value;
                    }
                    __ksFlushBoaLeases();
                  }
                  const v = __ksV8Ret(r);
                  if (__ksPrehydrateColdCount !== 0) __ksPrehydrateSlowRead(handle);
                  __ksTryExportAccPlan(lease, handle, keyId, 0, leaseFlags);
                  return v;
                }
                lease.phOnly = false;
                lease.flags[keyId] = fl & ~128;
                lease.valsByKey = null;
                lease.descsByKey = null;
                let kindOut = 0;
                let leaseVal = 0;
                if ((leaseFlags & 1) !== 0) {
                  if (r !== r) {
                    const w0 = mem[metaIdx + 2];
                    if ((w0 & 15) === 6) {
                      kindOut = 2;
                      leaseVal = mem[metaIdx + 3] + (w0 >>> 4) * 4294967296;
                    } else if ((w0 & 15) === 12) {
                      const buf = mem[metaIdx + 3] >>> 2;
                      kindOut = 2;
                      leaseVal = mem[buf + 4] + mem[buf + 5] * 4294967296;
                    } else {
                      kindOut = 1;
                    }
                  } else {
                    kindOut = 1;
                  }
                } else if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) {
                  if (r !== r && (mem[metaIdx + 2] & 15) === 11) {
                    const value = __ksV8Ret(r);
                    __ksPrehydrateSlowRead(handle);
                    __ksFlushBoaLeases();
                    return value;
                  }
                  __ksFlushBoaLeases();
                }
                const v = __ksV8Ret(r);
                if (kindOut !== 0 && curEpoch === __ksRefreshEpochView()[metaIdx + 6]) {
                  __ksLeaseRecord(handle, keyId, kindOut, kindOut === 2 ? leaseVal : v, leaseFlags);
                }
                __ksPrehydrateSlowRead(handle);
                return v;
              }
            }
          }
        }
      }
    } else if (lease !== undefined && lease.syms !== null &&
        lease.epoch === __ksRefreshEpochView()[metaIdx + 6]) {
      const hit = lease.syms.get(key);
      if (hit !== undefined) {
        if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
        return hit;
      }
    }
  }
  if (!indexFallback && !isFn && !inherited && isStrKey) {
    const idx = __ksSmallIdxObj[key];
    if (idx !== undefined) {
      const idxLease = lease !== undefined ? lease : __ksLeaseForHandle(handle);
      const curEpoch = leaseEpoch >= 0 ? leaseEpoch : __ksRefreshEpochView()[metaIdx + 6];
      const valid = idxLease !== undefined && idxLease.epoch === curEpoch;
      if (valid && idxLease.idxKind !== 0) {
        if (idx < idxLease.idxLen) {
          if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
          return idxLease.idxBuf[idx];
        }
        if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
        indexFallback = true;
      } else if (!valid || idxLease.idxTried !== true) {
        const armed = __ksIndexLeaseArm(handle);
        if (armed !== null) {
          if (idx < armed.idxLen) {
            if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
            return armed.idxBuf[idx];
          }
          if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
          indexFallback = true;
        }
      }
    }
  }
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  if (keyId !== 0 && !inherited && !isNew && !indexFallback) {
    if (lease !== undefined) {
      const mem = __ksRefreshEpochView();
      if (lease.epoch === mem[metaIdx + 6] && lease.flags !== null) {
        const kind = lease.flags[keyId] & 3;
        if (kind === 1) {
          if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
          return lease.vals[keyId];
        }
        if (kind === 2) {
          const m = __ksLeaseProxy(lease.vals[keyId]);
          if (m !== undefined) {
            if (handle === __ksPrehydratePendingHandle) __ksPrehydratePendingRead = 1;
            return m;
          }
        }
      }
    }
    if (!isFn) {
      if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
      const epochBefore = __ksRefreshEpochView()[metaIdx + 6];
      const r = __ksShimGetId(handle, keyId);
      const mem = __ksRefreshEpochView();
      const leaseFlags = mem[metaIdx + 4];
      let kind = 0;
      let leaseVal = 0;
      if ((leaseFlags & 1) !== 0) {
        if (r !== r) {
          const w0 = mem[metaIdx + 2];
          if ((w0 & 15) === 6) {
            kind = 2;
            leaseVal = mem[metaIdx + 3] + (w0 >>> 4) * 4294967296;
          } else if ((w0 & 15) === 12) {
            const buf = mem[metaIdx + 3] >>> 2;
            kind = 2;
            leaseVal = mem[buf + 4] + mem[buf + 5] * 4294967296;
          } else {
            kind = 1;
          }
        } else {
          kind = 1;
        }
      } else if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) {
        if (r !== r && (mem[metaIdx + 2] & 15) === 11) {
          const value = __ksV8Ret(r);
          __ksPrehydrateSlowRead(handle);
          __ksFlushBoaLeases();
          return value;
        }
        __ksFlushBoaLeases();
      }
      if ((leaseFlags & 1024) !== 0 && (leaseFlags & 1) === 0 && !isFn) {
        const ml = __ksLeaseEnsure(handle);
        if (ml !== null) {
          ml.phOnly = false;
          __ksLeaseMaps(ml);
          const cur = ml.flags[keyId];
          if (cur === undefined) {
            if (ml.count < __ksBoaLeaseMaxKeys) {
              ml.count += 1;
              ml.flags[keyId] = 128;
            }
          } else if ((cur & 3) === 0) {
            ml.flags[keyId] = cur | 128;
          }
          ml.valsByKey = null;
          ml.descsByKey = null;
        }
      }
      const v = __ksV8Ret(r);
      const epochAfter = __ksRefreshEpochView()[metaIdx + 6];
      if (kind !== 0 && epochBefore === epochAfter) {
        __ksLeaseRecord(handle, keyId, kind, kind === 2 ? leaseVal : v, leaseFlags);
      }
      if ((leaseFlags & 1024) !== 0 && !isFn && !inherited && epochBefore === epochAfter) {
        let accLease = __ksLeaseForHandle(handle);
        if (accLease === undefined) accLease = __ksLeaseEnsure(handle);
        if (accLease !== null) {
          __ksTryExportAccPlan(accLease, handle, keyId, 0, leaseFlags);
        }
      }
      __ksPrehydrateSlowRead(handle);
      return v;
    }
  }
  if (__ksLazyLive !== 0) {
    __ksWireValue(target);
    __ksWireValue(recv);
  }
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  const flags = (isFn ? 1 : 0) | (inherited ? 2 : 0) | (isNew ? 4 : 0);
  const slowMetaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  let slowMem0 = __ksRefreshEpochView();
  const slowEpoch = slowMem0[slowMetaIdx + 6];
  slowMem0[slowMetaIdx + 4] = 0;
  const r = ks_bridge_shim_get(
    handle,
    keyId,
    flags,
    keyId === 0 || isNew ? key : undefined,
    target,
    recv,
  );
  const slowMem = __ksRefreshEpochView();
  const slowFlags = slowMem[slowMetaIdx + 4];
  let slowKind = 0;
  let slowVal = 0;
  if (keyId !== 0 && (slowFlags & 1) !== 0) {
    if (r !== r) {
      const w0 = slowMem[slowMetaIdx + 2];
      if ((w0 & 15) === 6) {
        slowKind = 2;
        slowVal = slowMem[slowMetaIdx + 3] + (w0 >>> 4) * 4294967296;
      } else if ((w0 & 15) === 12) {
        const buf = slowMem[slowMetaIdx + 3] >>> 2;
        slowKind = 2;
        slowVal = slowMem[buf + 4] + slowMem[buf + 5] * 4294967296;
      } else {
        slowKind = 1;
      }
    } else {
      slowKind = 1;
    }
  }
  const sv = __ksV8Ret(r);
  if (slowKind !== 0 && slowEpoch === __ksRefreshEpochView()[slowMetaIdx + 6]) {
    __ksLeaseRecord(handle, keyId, slowKind, slowKind === 2 ? slowVal : sv, slowFlags);
  } else if (!isStrKey && !inherited && keyId === 0 && (slowFlags & 1) !== 0 &&
      sv !== undefined && slowEpoch === __ksRefreshEpochView()[slowMetaIdx + 6]) {
    const symLease = __ksLeaseEnsure(handle);
    if (symLease !== null && symLease.symCount < __ksBoaLeaseMaxKeys &&
        (symLease.syms === null || symLease.syms.get(key) === undefined)) {
      symLease.phOnly = false;
      if (symLease.syms === null) symLease.syms = __ksPrivMapNew();
      symLease.syms.set(key, sv);
      symLease.symCount += 1;
      __ksMarkLeaseLive();
    }
  }
  __ksPrehydrateSlowRead(handle);
  return sv;
}
function __ksBridgeTrapSet(target, key, val, recv) {
  const sl = target[__ksShellLease];
  const isStrKey = typeof key === "string";
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    isStrKey &&
    (target[__ksShellSelf] === recv || recv === undefined) &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    if (sl.newVals !== null) {
      sl.phOnly = false;
      sl.newVals = null;
      sl.valsByKey = null;
      sl.descsByKey = null;
    }
    if (sl.idxKind !== 0) {
      const idx = __ksSmallIdxObj[key];
      if (
        idx !== undefined &&
        idx < sl.idxLen &&
        (typeof val === "number" || __ksIndexValOk(sl.idxKind, val))
      ) {
        sl.idxBuf[idx] = val;
        if (!sl.idxDirty) {
          sl.phOnly = false;
          sl.idxDirty = true;
          __ksQueueDirtyLease(sl);
        }
        return true;
      }
    } else if (
      sl.flags !== null &&
      (key.length !== 29 || key !== "__ks_boa_handle_unwrap_7f2a__")
    ) {
      const fastKeyId = __ksKeyIdObj[key];
      if (fastKeyId !== undefined) {
        const fl = sl.flags[fastKeyId];
        if (
          (fl & 4) !== 0 &&
          (fl & 128) === 0 &&
          (val === undefined ||
            val === null ||
            typeof val === "boolean" ||
            typeof val === "number" ||
            (typeof val === "string" &&
              val.length <= 512 &&
              typeof wasm.ks_bridge_str_buf_ptr === "function"))
        ) {
          sl.phOnly = false;
          sl.vals[fastKeyId] = val;
          sl.flags[fastKeyId] = (fl & ~3) | 1;
          if (sl.valsByKey !== null) {
            if (val !== undefined) sl.valsByKey[key] = val;
            else sl.valsByKey = null;
          }
          if (sl.descsByKey !== null) sl.descsByKey = null;
          if (sl.dirty === null) sl.dirty = __ksObjectCreate(null);
          if (!sl.queued) __ksQueueDirtyLease(sl);
          sl.dirty[fastKeyId] = val;
          return true;
        }
        if ((fl & 128) !== 0 && sl.accSet !== null) {
          const accPlan = sl.accSet[fastKeyId];
          if (typeof accPlan === "object" && accPlan !== null) {
            const pr = __ksRunSmallPlan(
              accPlan,
              sl.handle,
              val,
              undefined,
              undefined,
              undefined,
              undefined,
              1,
              sl.epoch,
            );
            if (pr !== __ksPlanBail) {
              if (__ksProtoMethodLeaseCount !== 0) __ksInvalidateOtherLeases(sl.handle);
              return true;
            }
            if (__ksPlanShouldRetry(accPlan)) __ksReflectDelete(sl.accSet, fastKeyId);
          }
        }
      }
    }
  }
  let isFn;
  let handle;
  let lease;
  let inherited;
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    isStrKey &&
    (key.length !== 29 || key !== "__ks_boa_handle_unwrap_7f2a__") &&
    (recv === undefined || target[__ksShellSelf] === recv)
  ) {
    isFn = false;
    handle = sl.handle;
    inherited = false;
    lease = sl;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    if (handle === undefined) return false;
    inherited = __ksBridgeInherited(recv, handle);
    lease = __ksLeaseForHandle(handle);
    if (
      !isFn &&
      !inherited &&
      lease !== undefined &&
      recv !== undefined &&
      (sl === undefined || sl.gen !== __ksLeaseMapGen) &&
      __ksReflectIsExtensible(target)
    ) {
      __ksAttachShellLease(target, handle, recv);
    }
  }
  if (lease !== undefined && lease.newVals !== null) {
    lease.phOnly = false;
    lease.newVals = null;
    lease.valsByKey = null;
    lease.descsByKey = null;
  }
  let indexFallback = false;
  if (
    !isFn && !inherited && isStrKey &&
    lease !== undefined && lease.idxKind !== 0
  ) {
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    if (lease.epoch === __ksRefreshEpochView()[metaIdx + 6]) {
      const idx = __ksSmallIdxObj[key];
      if (idx !== undefined) {
        if (idx < lease.idxLen && __ksIndexValOk(lease.idxKind, val)) {
          lease.phOnly = false;
          lease.idxBuf[idx] = val;
          if (!lease.idxDirty) {
            lease.idxDirty = true;
            __ksQueueDirtyLease(lease);
          }
          return true;
        }
        if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
        __ksDropIndexLease(lease);
        indexFallback = true;
      }
    }
  }
  if (!isFn && !inherited && isStrKey && lease !== undefined &&
      lease.flags !== null) {
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    if (lease.epoch === __ksRefreshEpochView()[metaIdx + 6]) {
      const mk = __ksKeyIdObj[key];
      if (mk !== undefined && (lease.flags[mk] & 128) !== 0) {
        if (lease.accSet !== null) {
          const accPlan = lease.accSet[mk];
          if (typeof accPlan === "object" && accPlan !== null) {
            const curEpoch = __ksRefreshEpochView()[metaIdx + 6];
            const pr = __ksRunSmallPlan(
              accPlan,
              handle,
              val,
              undefined,
              undefined,
              undefined,
              undefined,
              1,
              curEpoch,
            );
            if (pr !== __ksPlanBail) {
              if (__ksProtoMethodLeaseCount !== 0) __ksInvalidateOtherLeases(handle);
              return true;
            }
            if (__ksPlanShouldRetry(accPlan)) {
              __ksReflectDelete(lease.accSet, mk);
            }
          }
        }
        if (typeof val === "number") {
          if (__ksProtoMethodLeaseCount !== 0) __ksInvalidateOtherLeases(handle);
          if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
          const r =
            __ksShimSetNumId !== null
              ? __ksShimSetNumId(handle, mk, val)
              : __ksShimSetId(handle, mk, 4, val);
          if (r === 2) {
            if (__ksBoaLeaseLive) __ksFlushBoaLeases();
            throw ks_bridge_take_ret();
          }
          const mem = __ksRefreshEpochView();
          const leaseFlags = mem[metaIdx + 4];
          if (r === 1) {
            if ((leaseFlags & 1024) === 0) {
              lease.phOnly = false;
              lease.flags[mk] = lease.flags[mk] & ~128;
              lease.valsByKey = null;
              lease.descsByKey = null;
            }
            __ksTryExportAccPlan(lease, handle, mk, 1, leaseFlags);
            if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) __ksFlushBoaLeases();
          } else if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) {
            __ksFlushBoaLeases();
          }
          return r === 1;
        }
        if (typeof val === "string") {
          if (__ksProtoMethodLeaseCount !== 0) __ksInvalidateOtherLeases(handle);
          if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
          const epochBefore = __ksRefreshEpochView()[metaIdx + 6];
          const sid = __ksLastStr === val ? __ksLastStrId : __ksStrToId.get(val);
          let r;
          if (sid !== undefined) {
            r = __ksSetIdStrId(handle, mk, sid);
          } else if (val.length > 0 && val.length <= 2048) {
            const flag = __ksEncodeString(val);
            if (flag !== 0) {
              r =
                __ksShimSetStrBufId !== null
                  ? __ksShimSetStrBufId(handle, mk, flag)
                  : __ksSetIdStrBuf(handle, mk, flag);
            }
          }
          if (r !== undefined) {
            const mem = __ksRefreshEpochView();
            const leaseFlags = mem[metaIdx + 4];
            if (r === 2) {
              if (leaseFlags === 0 && __ksBoaLeaseLive) __ksFlushBoaLeases();
              throw ks_bridge_take_ret();
            }
            if (r === 1 && (leaseFlags & 1024) !== 0) {
              __ksTryExportAccPlan(lease, handle, mk, 1, leaseFlags);
              if ((leaseFlags & 32) === 0 && __ksBoaLeaseLive) __ksFlushBoaLeases();
              return true;
            }
            if ((leaseFlags & 1024) === 0) {
              lease.phOnly = false;
              lease.flags[mk] = lease.flags[mk] & ~128;
              lease.valsByKey = null;
              lease.descsByKey = null;
            }
            if (r === 1 && leaseFlags !== 0 && mem[metaIdx + 6] === epochBefore) {
              if (__ksBoaLeaseInherited) __ksFlushBoaLeases();
              __ksLeaseRecord(handle, mk, 1, val, leaseFlags);
            } else if (r === 1 && leaseFlags === 0 && __ksBoaLeaseLive) {
              __ksFlushBoaLeases();
            }
            return r === 1;
          }
        }
      }
    }
  }
  if (!indexFallback && !isFn && !inherited && isStrKey) {
    const idx = __ksSmallIdxObj[key];
    if (idx !== undefined) {
      const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
      const valid = lease !== undefined && lease.epoch === __ksRefreshEpochView()[metaIdx + 6];
      if (valid && lease.idxKind !== 0) {
        if (idx < lease.idxLen && __ksIndexValOk(lease.idxKind, val)) {
          lease.phOnly = false;
          lease.idxBuf[idx] = val;
          if (!lease.idxDirty) {
            lease.idxDirty = true;
            __ksQueueDirtyLease(lease);
          }
          return true;
        }
        if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
        __ksDropIndexLease(lease);
        indexFallback = true;
      } else if (!valid || lease.idxTried !== true) {
        const armed = __ksIndexLeaseArm(handle);
        if (armed !== null) {
          if (idx < armed.idxLen && __ksIndexValOk(armed.idxKind, val)) {
            armed.phOnly = false;
            armed.idxBuf[idx] = val;
            armed.idxDirty = true;
            __ksQueueDirtyLease(armed);
            return true;
          }
          if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
          __ksDropIndexLease(armed);
          indexFallback = true;
        }
      }
    }
  }
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  const ownLeaseable = keyId !== 0 && !inherited && !isNew && !isFn && !indexFallback;
  if (ownLeaseable) {
    if (val === undefined || val === null || typeof val === "boolean" || typeof val === "number" ||
        (typeof val === "string" && val.length <= 512 &&
         typeof wasm.ks_bridge_str_buf_ptr === "function")) {
      if (lease !== undefined && lease.flags !== null && (lease.flags[keyId] & 4) !== 0) {
        const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
        const mem = __ksRefreshEpochView();
        if (lease.epoch === mem[metaIdx + 6]) {
          lease.phOnly = false;
          lease.vals[keyId] = val;
          lease.flags[keyId] = (lease.flags[keyId] & ~3) | 1;
          lease.valsByKey = null;
          lease.descsByKey = null;
          if (lease.dirty === null) lease.dirty = __ksObjectCreate(null);
          __ksQueueDirtyLease(lease);
          lease.dirty[keyId] = val;
          return true;
        }
      }
    }
  }
  if (__ksProtoMethodLeaseCount !== 0) __ksInvalidateOtherLeases(handle);
  if (ownLeaseable && typeof val === "number") {
    __ksFlushBoaLeases();
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    const r =
      __ksShimSetNumId !== null
        ? __ksShimSetNumId(handle, keyId, val)
        : __ksShimSetId(handle, keyId, 4, val);
    if (r === 2) throw ks_bridge_take_ret();
    const leaseFlags = __ksRefreshEpochView()[metaIdx + 4];
    if (r === 1 && (leaseFlags & 1024) !== 0) {
      const ml = __ksLeaseEnsure(handle);
      if (ml !== null) {
        ml.phOnly = false;
        __ksLeaseMaps(ml);
        const cur = ml.flags[keyId];
        if (cur === undefined) {
          if (ml.count < __ksBoaLeaseMaxKeys) {
            ml.count += 1;
            ml.flags[keyId] = 128;
          }
        } else if ((cur & 3) === 0) {
          ml.flags[keyId] = cur | 128;
        }
        ml.valsByKey = null;
        ml.descsByKey = null;
        __ksTryExportAccPlan(ml, handle, keyId, 1, leaseFlags);
      }
    }
    return r === 1;
  }
  if (keyId !== 0 && !inherited && !isNew && typeof val === "string") {
    if (__ksDirtyLeaseCount !== 0) __ksFlushBoaLeases();
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    const epochBefore = __ksRefreshEpochView()[metaIdx + 6];
    const id = __ksStrToId.get(val);
    let r;
    if (id !== undefined) {
      r = __ksSetIdStrId(handle, keyId, id);
    } else if (val.length <= 2048) {
      const flag = __ksEncodeString(val);
      if (flag !== 0) {
        r =
          __ksShimSetStrBufId !== null
            ? __ksShimSetStrBufId(handle, keyId, flag)
            : __ksSetIdStrBuf(handle, keyId, flag);
      }
    }
    if (r !== undefined) {
      const mem = __ksRefreshEpochView();
      const leaseFlags = mem[metaIdx + 4];
      if (r === 2) {
        if (leaseFlags === 0 && __ksBoaLeaseLive) __ksFlushBoaLeases();
        throw ks_bridge_take_ret();
      }
      if (r === 1 && (leaseFlags & 1024) !== 0) {
        if (__ksBoaLeaseLive) __ksFlushBoaLeases();
        const ml = __ksLeaseEnsure(handle);
        if (ml !== null) {
          ml.phOnly = false;
          __ksLeaseMaps(ml);
          const cur = ml.flags[keyId];
          if (cur === undefined) {
            if (ml.count < __ksBoaLeaseMaxKeys) {
              ml.count += 1;
              ml.flags[keyId] = 128;
            }
          } else if ((cur & 3) === 0) {
            ml.flags[keyId] = cur | 128;
          }
          ml.valsByKey = null;
          ml.descsByKey = null;
          __ksTryExportAccPlan(ml, handle, keyId, 1, leaseFlags);
        }
        return true;
      }
      if (r === 1 && leaseFlags !== 0 && mem[metaIdx + 6] === epochBefore) {
        if (__ksBoaLeaseInherited) __ksFlushBoaLeases();
        __ksLeaseRecord(handle, keyId, 1, val, leaseFlags);
      } else if (r === 1 && leaseFlags === 0) {
        __ksCtorPlanGen = (__ksCtorPlanGen + 1) | 0;
        if (__ksBoaLeaseLive) __ksFlushBoaLeases();
      }
      return r === 1;
    }
  }
  const vt = typeof val === "number" ? 4 : __ksValTag(val);
  const vn = vt >= 10 && vt <= 13 ? __ksArgHandle : vt === 4 ? val : 0;
  if (keyId !== 0 && !inherited && !isNew && (vt <= 4 || vt === 10 || vt === 13)) {
    __ksCtorPlanGen = (__ksCtorPlanGen + 1) | 0;
    __ksFlushBoaLeases();
    const r = __ksShimSetId(handle, keyId, vt, vn);
    if (r === 2) throw ks_bridge_take_ret();
    return r === 1;
  }
  __ksCtorPlanGen = (__ksCtorPlanGen + 1) | 0;
  __ksFlushBoaLeases();
  if (__ksLazyLive !== 0) {
    __ksWireValue(target);
    __ksWireValue(recv);
    __ksWireValue(val);
  }
  const flags = (inherited ? 2 : 0) | (isNew ? 4 : 0) | (vt << 4);
  return ks_bridge_shim_set(
    handle,
    keyId,
    flags,
    vn,
    vt <= 4 || vt === 13 ? undefined : val,
    keyId === 0 || isNew ? key : undefined,
    undefined,
    inherited ? recv : undefined,
  );
}
function __ksBridgeTrapHas(target, key) {
  const sl = target[__ksShellLease];
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    typeof key === "string" &&
    sl.newVals === null &&
    sl.flags !== null &&
    __ksDirtyLeaseCount === 0 &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    const fastKeyId = __ksKeyIdObj[key];
    if (fastKeyId !== undefined) {
      const fl = sl.flags[fastKeyId];
      if (fl !== undefined) return (fl & 64) === 0;
    }
  }
  let isFn;
  let handle;
  let lease;
  if (sl !== undefined && sl.gen === __ksLeaseMapGen) {
    isFn = false;
    handle = sl.handle;
    lease = sl;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    if (handle === undefined) return false;
    if (isFn && key === "prototype") return true;
  }
  if (!isFn && typeof key === "string") {
    if (lease === undefined) lease = __ksLeaseForHandle(handle);
    if (lease !== undefined && lease.newVals !== null &&
        lease.epoch === __ksLeaseEpochNow()) {
      const nv = lease.newVals[key];
      if (nv !== undefined || key in lease.newVals) {
        return true;
      }
    }
  }
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  if (__ksDirtyLeaseCount !== 0) {
    __ksFlushBoaLeases();
  } else if (keyId !== 0 && !isNew) {
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    if (lease === undefined) lease = __ksLeaseForHandle(handle);
    if (lease !== undefined) {
      const mem = getUint32ArrayMemory0();
      const fl = lease.flags === null ? undefined : lease.flags[keyId];
      if (lease.epoch === mem[metaIdx + 6] && fl !== undefined) return (fl & 64) === 0;
    }
  }
  const flags = (isFn ? 1 : 0) | (isNew ? 4 : 0);
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  const epoch = getUint32ArrayMemory0()[metaIdx + 6];
  const found = ks_bridge_shim_has(handle, keyId, flags, keyId === 0 || isNew ? key : undefined, target);
  const mem = getUint32ArrayMemory0();
  const hasFlags = mem[metaIdx + 4] & (32 | 64);
  if (keyId !== 0 && hasFlags !== 0 && mem[metaIdx + 6] === epoch) {
    const lease = __ksLeaseEnsure(handle);
    if (lease !== null) {
      if (lease.flags === null) {
        lease.phOnly = false;
        lease.valsByKey = null;
        lease.descsByKey = null;
        lease.flags = __ksObjectCreate(null);
        lease.used = [];
        lease.usedFlags = lease.flags;
      }
      if (lease.flags[keyId] !== undefined || lease.count < __ksBoaLeaseMaxKeys) {
        lease.phOnly = false;
        if (lease.flags[keyId] === undefined) {
          lease.count += 1;
          if (lease.used !== null && lease.usedFlags === lease.flags &&
              lease.used.length < 32) {
            lease.used[lease.used.length] = keyId;
          }
        }
        lease.flags[keyId] = found ? 32 : 64;
        lease.valsByKey = null;
        lease.descsByKey = null;
        __ksMarkLeaseLive();
      }
    }
  }
  return found;
}
function __ksBridgeTrapOwnKeys(target) {
  const sl = target[__ksShellLease];
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    sl.keys !== null &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    return sl.keys;
  }
  let isFn;
  let handle;
  let lease;
  if (sl !== undefined && sl.gen === __ksLeaseMapGen) {
    isFn = false;
    handle = sl.handle;
    lease = sl;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    if (handle === undefined) return [];
    lease = undefined;
  }
  const extensible = !isFn && __ksReflectIsExtensible(target);
  if (extensible) {
    if (lease === undefined) lease = __ksLeaseForHandle(handle);
    if (lease !== undefined && lease.keys !== null && lease.epoch === __ksLeaseEpochNow()) {
      return lease.keys;
    }
  }
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  let mem = __ksRefreshEpochView();
  const epochBefore = mem[metaIdx + 6];
  const keys = ks_bridge_shim_own_keys(target);
  mem = __ksRefreshEpochView();
  const phIdx = __ksPrehydrateIdx();
  if (extensible && __ksArrIsArray(keys) && epochBefore === mem[metaIdx + 6]) {
    if (phIdx >= 0 && mem[phIdx] !== 0) __ksApplyPrehydrate(phIdx);
    const lease = __ksLeaseEnsure(handle);
    if (lease !== null) {
      lease.phOnly = false;
      lease.keys = keys;
      __ksMarkLeaseLive();
    }
  } else if (phIdx >= 0 && mem[phIdx] !== 0) {
    mem[phIdx] = 0;
  }
  return keys;
}
function __ksLeaseDescriptor(lease, keyId) {
  if (lease.flags === null || lease.vals === null) return undefined;
  const fl = lease.flags[keyId];
  if (fl === undefined) return undefined;
  const kind = fl & 3;
  if ((kind !== 1 && kind !== 2) || (fl & 56) !== 56) return undefined;
  const value = kind === 2 ? __ksLeaseProxy(lease.vals[keyId]) : lease.vals[keyId];
  if (kind === 2) {
    if (value === undefined) return undefined;
    return {
      value,
      writable: (fl & 4) !== 0,
      enumerable: true,
      configurable: true,
    };
  }
  let descs = lease.descs;
  if (descs === undefined) {
    descs = __ksObjectCreate(null);
    lease.phOnly = false;
    lease.descs = descs;
  }
  let d = descs[keyId];
  if (d !== undefined) {
    if (d.__ksFl !== fl) {
      d.writable = (fl & 4) !== 0;
      d.enumerable = true;
      d.configurable = true;
      d.__ksFl = fl;
    }
    if (d.value !== value) d.value = value;
    return d;
  }
  d = {
    value,
    writable: (fl & 4) !== 0,
    enumerable: true,
    configurable: true,
  };
  __ksReflectDefine(d, "__ksFl", {
    value: fl,
    writable: true,
    enumerable: false,
    configurable: false,
  });
  descs[keyId] = d;
  return d;
}
function __ksBridgeTrapGetOwnPropertyDescriptor(target, key) {
  const sl = target[__ksShellLease];
  const slValid = sl !== undefined && sl.gen === __ksLeaseMapGen;
  const isStrKey = typeof key === "string";
  if (
    slValid &&
    isStrKey &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    const dbk = sl.descsByKey;
    if (dbk !== null) {
      const d = dbk[key];
      if (d !== undefined) {
        if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
          __ksPrehydratePendingRead = 1;
        }
        return d;
      }
    }
    const fastKeyId = __ksKeyIdObj[key];
    if (fastKeyId !== undefined) {
      const descs = sl.descs;
      if (descs !== undefined) {
        const d = descs[fastKeyId];
        if (d !== undefined && sl.flags !== null && sl.vals !== null &&
            d.__ksFl === sl.flags[fastKeyId]) {
          const v = sl.vals[fastKeyId];
          if (d.value !== v) d.value = v;
          if (sl.descsByKey === null) sl.descsByKey = __ksObjectCreate(null);
          sl.descsByKey[key] = d;
          if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
            __ksPrehydratePendingRead = 1;
          }
          return d;
        }
      }
      const fastDesc = __ksLeaseDescriptor(sl, fastKeyId);
      if (fastDesc !== undefined) {
        if (sl.flags !== null) {
          const fl = sl.flags[fastKeyId];
          if ((fl & 3) === 1 && (fl & 56) === 56) {
            if (sl.descsByKey === null) sl.descsByKey = __ksObjectCreate(null);
            sl.descsByKey[key] = fastDesc;
          }
        }
        if (__ksPrehydratePendingHandle !== 0 && __ksPrehydratePendingHandle === sl.handle) {
          __ksPrehydratePendingRead = 1;
        }
        return fastDesc;
      }
    }
  }
  let isFn;
  let handle;
  let lease;
  if (slValid) {
    isFn = false;
    handle = sl.handle;
    lease = sl;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    if (handle === undefined) return undefined;
    lease = undefined;
  }
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  let mem = __ksRefreshEpochView();
  if (!isFn && isStrKey) {
    const keyId = __ksKeyIdObj[key];
    if (keyId !== undefined) {
      if (lease === undefined) lease = __ksLeaseForHandle(handle);
      if (lease !== undefined && lease.flags !== null &&
          lease.epoch === mem[metaIdx + 6]) {
        const cachedDesc = __ksLeaseDescriptor(lease, keyId);
        if (cachedDesc !== undefined) {
          if (lease.flags !== null) {
            const fl = lease.flags[keyId];
            if ((fl & 3) === 1 && (fl & 56) === 56) {
              if (lease.descsByKey === null) lease.descsByKey = __ksObjectCreate(null);
              lease.descsByKey[key] = cachedDesc;
            }
          }
          return cachedDesc;
        }
      }
    }
  }
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  mem = __ksRefreshEpochView();
  const epochBefore = mem[metaIdx + 6];
  const d = ks_bridge_shim_gopd(target, key);
  mem = __ksRefreshEpochView();
  if (
    !isFn &&
    d !== undefined &&
    d !== null &&
    typeof d === "object" &&
    isStrKey &&
    __ksReflectIsExtensible(target) &&
    mem[metaIdx + 6] === epochBefore &&
    d.configurable === true &&
    d.enumerable === true &&
    __ksHasOwnFn(d, "value")
  ) {
    const keyId = __ksKeyIdObj[key];
    if (keyId !== undefined) {
      const value = d.value;
      const t = typeof value;
      if (
        t === "number" ||
        t === "boolean" ||
        value === undefined ||
        value === null ||
        (t === "string" && value.length <= 512)
      ) {
        const writeLease = __ksLeaseEnsure(handle);
        if (writeLease !== null && writeLease.epoch === mem[metaIdx + 6]) {
          if (writeLease.idxKind !== 0 && __ksIndexKey(key) >= 0) return d;
          writeLease.phOnly = false;
          __ksLeaseMaps(writeLease);
          if (writeLease.vals === null) writeLease.vals = __ksObjectCreate(null);
          if (writeLease.flags[keyId] === undefined) {
            if (writeLease.count >= __ksBoaLeaseMaxKeys) return d;
            writeLease.count += 1;
            if (writeLease.used !== null && writeLease.usedFlags === writeLease.flags &&
                writeLease.used.length < 32) {
              writeLease.used[writeLease.used.length] = keyId;
            }
          }
          writeLease.flags[keyId] = 1 | (d.writable === true ? 4 : 0) | 8 | 16 | 32;
          writeLease.vals[keyId] = value;
          writeLease.valsByKey = null;
          writeLease.descsByKey = null;
          __ksMarkLeaseLive();
        }
      }
    }
  }
  return d;
}
function __ksBridgeTrapGetPrototypeOf(target) {
  const sl = target[__ksShellLease];
  if (
    sl !== undefined &&
    sl.gen === __ksLeaseMapGen &&
    sl.protoSet === true &&
    __ksEpochU32 !== null &&
    sl.epoch === __ksEpochU32[__ksEpochOff]
  ) {
    if (sl.protoIsObj === true) return __ksObjectProto;
    if (sl.proto === null) return null;
    if (sl.proto !== undefined) {
      const p = __ksDirectCall(__ksWeakRefDeref, sl.proto);
      if (p !== undefined) return p;
    }
  }
  let isFn;
  let handle;
  let lease;
  if (sl !== undefined && sl.gen === __ksLeaseMapGen) {
    isFn = false;
    handle = sl.handle;
    lease = sl;
  } else {
    isFn = typeof target === "function";
    handle = __ksBridgeHandle(target, isFn);
    lease = undefined;
  }
  if (handle !== undefined && !isFn) {
    const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
    const mem = __ksRefreshEpochView();
    if (lease === undefined) lease = __ksLeaseForHandle(handle);
    if (lease !== undefined && lease.epoch === mem[metaIdx + 6] && lease.protoSet === true) {
      if (lease.protoIsObj === true) return __ksObjectProto;
      if (lease.proto === null) return null;
      if (lease.proto !== undefined) {
        const p = __ksDirectCall(__ksWeakRefDeref, lease.proto);
        if (p !== undefined) return p;
      }
    }
  }
  if (__ksDirtyLeaseCount !== 0) __ksFlushDirtyLeases();
  const metaIdx = __ksRetMetaIdx < 0 ? __ksMetaIdx() : __ksRetMetaIdx;
  const protoMem = __ksRefreshEpochView();
  const epochBefore = protoMem[metaIdx + 6];
  protoMem[metaIdx + 4] = 0;
  const p = ks_bridge_shim_get_proto(target);
  if (handle !== undefined && !isFn) {
    const mem = __ksRefreshEpochView();
    const writeLease = (mem[metaIdx + 4] & 128) !== 0 ? __ksLeaseEnsure(handle) : null;
    if (
      writeLease !== null &&
      writeLease.epoch === mem[metaIdx + 6] &&
      mem[metaIdx + 6] === epochBefore
    ) {
      writeLease.phOnly = false;
      writeLease.protoSet = true;
      if (p === null) {
        writeLease.protoIsObj = false;
        writeLease.proto = null;
      } else if (p === __ksObjectProto) {
        writeLease.protoIsObj = true;
        writeLease.proto = undefined;
      } else if (
        p !== undefined &&
        __ksWeakRefCtor !== null &&
        (typeof p === "object" || typeof p === "function")
      ) {
        writeLease.protoIsObj = false;
        writeLease.proto = __ksNewWeakRef(p);
      } else {
        writeLease.protoIsObj = false;
        writeLease.proto = undefined;
      }
      __ksMarkLeaseLive();
    }
  }
  return p;
}
let __ksBridgeProxyTraps = null;
function __ks_bridge_proxy_traps() {
  __ksBindRawWasm();
  if (__ksBridgeProxyTraps !== null) return __ksBridgeProxyTraps;
  __ksBridgeProxyTraps = [
    __ksBridgeTrapGet,
    __ksBridgeTrapSet,
    __ksBridgeTrapHas,
    __ksBridgeTrapOwnKeys,
    __ksBridgeTrapGetOwnPropertyDescriptor,
    __ksBridgeTrapGetPrototypeOf,
  ];
  return __ksBridgeProxyTraps;
}
function __ks_v8_own_keys_str(obj) {
  const keys = __ksReflectOwnKeys(obj);
  const n = keys.length;
  if (n === 0) return "";
  for (let i = 0; i < n; i++) {
    const k = keys[i];
    if (typeof k !== "string" || __ksStrIndexOfFn(k, __ksNul) !== -1) {
      return null;
    }
  }
  return __ksMark + __ksArrayJoinFn(keys, __ksNul);
}
function __ks_v8_own_keys_str_slot(slot) {
  return __ks_v8_own_keys_str(__ksV8Mirror[slot]);
}
const __ksTrackedProxies = new WeakSet();
__ksReflectSetProto(__ksTrackedProxies, __ksPrivWsProto);
const __ksTaBufIds = new WeakMap();
__ksReflectSetProto(__ksTaBufIds, __ksPrivWmProto);
let __ksTaBufNextId = 0;
let __ksProxyTrackingActive = false;
let __ksProxyWrapper = null;
function __ksBufId(buf) {
  let id = __ksTaBufIds.get(buf);
  if (id !== undefined) return id;
  __ksTaBufNextId = (__ksTaBufNextId + 1) >>> 0;
  if (__ksTaBufNextId === 0) __ksTaBufNextId = 1;
  id = __ksTaBufNextId;
  __ksTaBufIds.set(buf, id);
  return id;
}
let __ksScratchIdx = -1;
function __ksScratchBufIdx() {
  let idx = __ksScratchIdx;
  if (idx < 0) {
    idx = wasm.ks_bridge_idx_scratch_ptr() >>> 2;
    __ksScratchIdx = idx;
  }
  return idx;
}
let __ksScratchF64Buf = null;
let __ksScratchF64View = null;
function __ksScratchF64() {
  const mem = getUint32ArrayMemory0();
  if (__ksScratchF64View !== null && __ksScratchF64.mem === mem) return __ksScratchF64View;
  const ptr = __ksScratchBufIdx() * 4;
  if ((ptr & 7) !== 0) return null;
  const buffer = __ksDirectCall(__ksTaBufferGet, mem);
  const avail = buffer.byteLength - ptr;
  if (avail < 8) return null;
  if (__ksScratchF64View === null || buffer !== __ksScratchF64Buf) {
    const words = avail >>> 3;
    const cap = words < 256 ? words : 256;
    __ksScratchF64Buf = buffer;
    __ksScratchF64View = new __ksF64ArrayCtor(buffer, ptr, cap);
    if (__ksScratchF64.setFn === undefined) {
      __ksScratchF64.setFn = __ksGetOwnPropDesc(__ksTaProto, "set").value;
    }
  }
  __ksScratchF64.mem = mem;
  return __ksScratchF64View;
}
let __ksShimF64Buf = null;
let __ksShimF64View = null;
function __ksShimF64() {
  const mem = getUint32ArrayMemory0();
  if (__ksShimF64View !== null && __ksShimF64.mem === mem) return __ksShimF64View;
  const ptr = __ksShimIdxBufIdx() * 4;
  if ((ptr & 7) !== 0) return null;
  const buffer = __ksDirectCall(__ksTaBufferGet, mem);
  const avail = buffer.byteLength - ptr;
  if (avail < 8) return null;
  if (__ksShimF64View === null || buffer !== __ksShimF64Buf) {
    const words = avail >>> 3;
    const cap = words < 256 ? words : 256;
    __ksShimF64Buf = buffer;
    __ksShimF64View = new __ksF64ArrayCtor(buffer, ptr, cap);
    if (__ksShimF64.setFn === undefined) {
      __ksShimF64.setFn = __ksGetOwnPropDesc(__ksTaProto, "set").value;
    }
  }
  __ksShimF64.mem = mem;
  return __ksShimF64View;
}
function __ksLeaseableObjValue(v) {
  if (!__ksProxyTrackingActive) {
    if (__ksTaByteLengthGet !== undefined) {
      try {
        __ksDirectCall(__ksTaByteLengthGet, v);
        return true;
      } catch (e) {
        return false;
      }
    }
    return false;
  }
  if (__ksChainUnsafe.has(v)) return false;
  const proto = __ksReflectGetProto(v);
  if (proto === __ksObjectProto || proto === null) return true;
  if (proto === __ksArrProto && __ksArrIsArray(v)) return true;
  if (__ksTaByteLengthGet !== undefined) {
    try {
      __ksDirectCall(__ksTaByteLengthGet, v);
      return true;
    } catch (e) {
      return false;
    }
  }
  return false;
}
function __ksLeaseableValue(v) {
  if (v === undefined || v === null) return true;
  const t = typeof v;
  if (t === "boolean" || t === "number") return true;
  if (t === "string") return v.length <= 512;
  if (t === "function") return __ksV8FnHandles.get(v) !== undefined;
  if (t === "object") return __ksLeaseableObjValue(v);
  return false;
}
function __ksLeaseableInherited(v) {
  return v === null || (typeof v !== "object" && __ksLeaseableValue(v));
}
function __ksCallMaybe(fn, recv) {
  return fn === null || fn === undefined ? undefined : __ksDirectCall(fn, recv);
}
function __ksProtoNumericSetters(proto) {
  const keys = __ksGetOwnPropNames(proto);
  for (let i = 0; i < keys.length; i++) {
    const key = keys[i];
    const c = __ksDirectCall(__ksCharCodeAt, key, 0);
    if (c < 48 || c > 57) continue;
    const idx = key >>> 0;
    if (idx === 4294967295 || key !== idx + "") continue;
    const desc = __ksReflectGopd(proto, key);
    if (desc !== undefined && __ksHasOwnFn(desc, "set") && desc.set !== undefined) return true;
  }
  return false;
}
function __ksArrayProtoNumericSetters() {
  return __ksProtoNumericSetters(__ksArrProto) || __ksProtoNumericSetters(__ksObjectProto);
}
function __ks_v8_get_id_lease(slot, keyId, allowFallback) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  const meta = __ksMetaIdx();
  let mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 8] = 0;
  const obj = __ksV8Mirror[slot];
  const key = __ksBoaKeys[keyId];
  let negFlags = 32;
  try {
    const known = __ksHintGet(slot, keyId);
    if (known !== undefined) {
      negFlags = known & 0x7f;
      if (!allowFallback) return 0;
      const r = __ksHostRet(obj[key]);
      mem = getUint32ArrayMemory0();
      mem[meta + 4] = 16 | negFlags;
      mem[meta + 8] = 0;
      return r;
    }
    if (
      obj !== null &&
      (typeof obj === "object" || typeof obj === "function") &&
      (obj === __ksObjectProto || !__ksChainUnsafe.has(obj))
    ) {
      const proto = __ksReflectGetProto(obj);
      const plain = proto === __ksObjectProto || proto === null;
      let desc = __ksProxyTrackingActive ? __ksReflectGopd(obj, key) : undefined;
      let inherited = false;
      let safe = plain;
      let holderWord = 0;
      if (__ksProxyTrackingActive && !__ksArrayBufferIsView(obj) && !__ksArrIsArray(obj)) {
        if (desc !== undefined) {
          safe = proto === null || proto === __ksObjectProto || !__ksV8ChainMayRunJS(proto);
        } else {
          let cur = proto;
          for (let i = 0; i < 8 && cur !== null; i++) {
            if (cur !== __ksObjectProto) {
              if (
                (typeof cur !== "object" && typeof cur !== "function") ||
                __ksChainUnsafe.has(cur)
              ) break;
            }
            const d = __ksReflectGopd(cur, key);
            if (d !== undefined) {
              desc = d;
              inherited = true;
              safe = true;
              __ksV8ProtoObjs.add(cur);
              const hslot = __ksV8MirrorSlots.get(cur);
              if (hslot !== undefined) holderWord = (hslot + 1) >>> 0;
              break;
            }
            if (cur === __ksObjectProto) break;
            cur = __ksReflectGetProto(cur);
          }
        }
      }
      if (
        __ksProxyTrackingActive &&
        safe
      ) {
        negFlags = 64;
        let setMayRun = desc !== undefined;
        if (desc !== undefined && __ksHasOwnFn(desc, "value")) {
          setMayRun = false;
          const value = __ksReflectGet(desc, "value");
          const fn = typeof value === "function";
          if (
            (!fn || (key !== "constructor" && key !== "DOMException")) &&
            (inherited ? __ksLeaseableInherited(value) : __ksLeaseableValue(value))
          ) {
            const flags =
              1 |
              (inherited ? 256 : 0) |
              (fn ? 512 : 0) |
              (!inherited && desc.writable === true ? 2 : 0) |
              (!inherited && desc.enumerable === true ? 4 : 0) |
              (!inherited && desc.configurable === true ? 8 : 0);
            const r = __ksHostRet(value);
            mem = getUint32ArrayMemory0();
            mem[meta + 4] = flags;
            mem[meta + 8] = holderWord;
            if (
              !inherited &&
              !__ksChainUnsafe.has(obj) &&
              !__ksTrackedProxies.has(obj)
            ) {
              const vt = typeof value;
              const packable =
                vt === "number" ||
                vt === "boolean" ||
                value === null ||
                value === undefined ||
                (vt === "string" && __ksStrToId.get(value) !== undefined);
              const packIdx = packable ? __ksConstructPackIdx() : -1;
              if (packIdx >= 0 && getUint32ArrayMemory0()[packIdx] === 0) {
                const keys = __ksObjectKeys(obj);
                if (keys.length >= 2 && keys.length <= 16) {
                  const limit = keys.length < 8 ? keys.length : 8;
                  let count = 0;
                  let pm = getUint32ArrayMemory0();
                  for (let i = 0; i < limit && count < 7; i++) {
                    const pkey = keys[i];
                    if (typeof pkey !== "string") continue;
                    const pkeyId = __ksBoaKeyIds.get(pkey);
                    if (pkeyId === undefined || pkeyId === keyId) continue;
                    const pdesc = __ksReflectGopd(obj, pkey);
                    if (
                      pdesc === undefined ||
                      !__ksHasOwnFn(pdesc, "value") ||
                      pdesc.writable !== true
                    ) {
                      continue;
                    }
                    const pval = pdesc.value;
                    const pt = typeof pval;
                    let tag = 0;
                    let lo = 0;
                    let hi = 0;
                    if (pval === undefined) tag = 0;
                    else if (pval === null) tag = 1;
                    else if (pval === false) tag = 2;
                    else if (pval === true) tag = 3;
                    else if (pt === "number") {
                      tag = 4;
                      __ksF64Bits[0] = pval;
                      lo = __ksF64Words[0];
                      hi = __ksF64Words[1];
                    } else if (pt === "string") {
                      const sid = __ksStrToId.get(pval);
                      if (sid === undefined) continue;
                      tag = 5;
                      lo = sid;
                    } else continue;
                    const base = packIdx + 1 + count * 4;
                    pm[base] = pkeyId;
                    pm[base + 1] =
                      tag |
                      16 |
                      (pdesc.enumerable === true ? 32 : 0) |
                      (pdesc.configurable === true ? 64 : 0);
                    pm[base + 2] = lo >>> 0;
                    pm[base + 3] = hi >>> 0;
                    count += 1;
                  }
                  if (count !== 0) {
                    pm = getUint32ArrayMemory0();
                    pm[packIdx + 29] = slot;
                    pm[packIdx + 30] = keyId;
                    pm[packIdx] = (0x80000000 | count) >>> 0;
                  }
                }
              }
            }
            __ksRecentDirectCall = false;
            return r;
          }
          if (fn && __ksV8FnHandles.get(value) === undefined) negFlags = 0;
        }
        if (desc !== undefined && (negFlags !== 0 || setMayRun)) {
          __ksHintSet(slot, keyId, negFlags | (setMayRun ? 0x80 : 0));
        }
        if (!allowFallback) {
          if (
            desc === undefined &&
            plain &&
            typeof obj === "object" &&
            !__ksArrayBufferIsView(obj) &&
            !__ksArrIsArray(obj) &&
            !__ksChainUnsafe.has(obj) &&
            __ksReflectIsExtensible(obj)
          ) {
            mem = getUint32ArrayMemory0();
            mem[meta + 4] = 1024;
            mem[meta + 8] = 0;
          }
          return 0;
        }
        const r = __ksHostRet(obj[key]);
        mem = getUint32ArrayMemory0();
        mem[meta + 4] = 16 | negFlags;
        mem[meta + 8] = 0;
        return r;
      }
      if (
        __ksProxyTrackingActive &&
        key === "length" &&
        proto === __ksArrProto &&
        __ksArrIsArray(obj) &&
        !__ksChainUnsafe.has(obj)
      ) {
        const lenDesc = __ksReflectGopd(obj, "length");
        if (
          lenDesc !== undefined &&
          __ksHasOwnFn(lenDesc, "value") &&
          typeof lenDesc.value === "number"
        ) {
          const r = __ksHostRet(lenDesc.value);
          mem = getUint32ArrayMemory0();
          mem[meta + 4] = 1 | 128;
          mem[meta + 8] = 0;
          __ksRecentDirectCall = false;
          return r;
        }
      }
      // Immutable TypedArray length/byteLength/byteOffset for non-resizable views.
      if (key === "length" || key === "byteLength" || key === "byteOffset") {
        const getter =
          key === "length"
            ? __ksTaLengthGet
            : key === "byteLength"
              ? __ksTaByteLengthGet
              : __ksTaByteOffsetGet;
        try {
          const value = __ksDirectCall(getter, obj);
          const tp = __ksReflectGetProto(obj);
          if (
            typeof value === "number" &&
            __ksReflectGopd(obj, key) === undefined &&
            tp !== null &&
            __ksReflectGetProto(tp) === __ksTaProto &&
            __ksReflectGopd(tp, key) === undefined
          ) {
            const protoDesc = __ksReflectGopd(__ksTaProto, key);
            const buf = __ksDirectCall(__ksTaBufferGet, obj);
            if (
              protoDesc !== undefined &&
              protoDesc.get === getter &&
              __ksReflectGetProto(buf) === __ksArrayBufferProto &&
              __ksCallMaybe(__ksAbDetachedGet, buf) !== true &&
              __ksCallMaybe(__ksAbResizableGet, buf) !== true
            ) {
              const r = __ksHostRet(value);
              mem = getUint32ArrayMemory0();
              mem[meta + 4] = 1 | 128;
              mem[meta + 8] = 0;
              __ksRecentDirectCall = false;
              return r;
            }
          }
        } catch (e) {}
      }
      __ksHintSet(slot, keyId, 32 | 0x80);
      if (!allowFallback) return 0;
      const r = __ksHostRet(obj[key]);
      mem = getUint32ArrayMemory0();
      mem[meta + 4] = 16 | 32;
      mem[meta + 8] = 0;
      return r;
    }
    if (obj !== null && (typeof obj === "object" || typeof obj === "function")) {
      __ksHintSet(slot, keyId, 32 | 0x80);
    }
    if (!allowFallback) return 0;
    const r = __ksHostRet(obj[key]);
    mem = getUint32ArrayMemory0();
    mem[meta + 4] = 16 | 32;
    mem[meta + 8] = 0;
    return r;
  } catch (e) {
    if (!allowFallback) return 0;
    const r = __ksThrowRet(e);
    mem = getUint32ArrayMemory0();
    mem[meta + 4] = 16 | negFlags;
    mem[meta + 8] = 0;
    return r;
  }
}
let __ksTaKind = 0;
let __ksTaElemSize = 0;
let __ksTaProtoCur = null;
let __ksTaBufCur = null;
function __ksTaScratchClear() {
  __ksTaKind = 0;
  __ksTaElemSize = 0;
  __ksTaProtoCur = null;
  __ksTaBufCur = null;
}
function __ksCheckPristineTa(obj) {
  if (obj === null || typeof obj !== "object") return false;
  if (!__ksArrayBufferIsView(obj)) return false;
  if (__ksIsProxy(obj)) return false;
  const proto = __ksReflectGetProto(obj);
  let kind = 0;
  let elemSize = 0;
  if (proto === __ksTaProtoF32) { kind = 1; elemSize = 4; }
  else if (proto === __ksTaProtoI32) { kind = 2; elemSize = 4; }
  else if (proto === __ksTaProtoU8) { kind = 3; elemSize = 1; }
  else if (proto === __ksTaProtoU32) { kind = 4; elemSize = 4; }
  else if (proto === __ksTaProtoF64) { kind = 5; elemSize = 8; }
  else if (proto === __ksTaProtoI8) { kind = 6; elemSize = 1; }
  else if (proto === __ksTaProtoU16) { kind = 7; elemSize = 2; }
  else if (proto === __ksTaProtoI16) { kind = 8; elemSize = 2; }
  else if (proto === __ksTaProtoClamped) { kind = 9; elemSize = 1; }
  else return false;
  if (__ksReflectGetProto(proto) !== __ksTaProto) return false;
  let buf = null;
  try {
    buf = __ksDirectCall(__ksTaBufferGet, obj);
  } catch (e) {
    return false;
  }
  if (buf === null || typeof buf !== "object") return false;
  if (__ksIsProxy(buf)) return false;
  if (__ksReflectGetProto(buf) !== __ksArrayBufferProto) return false;
  if (__ksCallMaybe(__ksAbDetachedGet, buf) === true) return false;
  if (__ksCallMaybe(__ksAbResizableGet, buf) === true) return false;
  if (
    __ksHasOwnFn(obj, "length") ||
    __ksHasOwnFn(obj, "byteLength") ||
    __ksHasOwnFn(obj, "byteOffset") ||
    __ksHasOwnFn(proto, "length") ||
    __ksHasOwnFn(proto, "byteLength") ||
    __ksHasOwnFn(proto, "byteOffset")
  ) {
    return false;
  }
  const lp = __ksReflectGopd(__ksTaProto, "length");
  const bp = __ksReflectGopd(__ksTaProto, "byteLength");
  const op = __ksReflectGopd(__ksTaProto, "byteOffset");
  if (
    lp === undefined ||
    lp.get !== __ksTaLengthGet ||
    bp === undefined ||
    bp.get !== __ksTaByteLengthGet ||
    op === undefined ||
    op.get !== __ksTaByteOffsetGet
  ) {
    return false;
  }
  __ksTaKind = kind;
  __ksTaElemSize = elemSize;
  __ksTaProtoCur = proto;
  __ksTaBufCur = buf;
  return true;
}
function __ksCheckTaSubarrayPristine(obj, kind, proto) {
  if (__ksHasOwnFn(obj, "subarray") || __ksHasOwnFn(proto, "subarray")) return false;
  const sd = __ksReflectGopd(__ksTaProto, "subarray");
  if (
    sd === undefined ||
    !__ksHasOwnFn(sd, "value") ||
    sd.value !== __ksOrigTaSubarray ||
    typeof __ksOrigTaSubarray !== "function"
  ) {
    return false;
  }
  if (__ksHasOwnFn(obj, "constructor")) return false;
  const cd = __ksReflectGopd(proto, "constructor");
  const expectedCtor = __ksTaCtors[kind];
  if (
    cd === undefined ||
    !__ksHasOwnFn(cd, "value") ||
    cd.value !== expectedCtor ||
    typeof expectedCtor !== "function"
  ) {
    return false;
  }
  if (__ksHasOwnFn(expectedCtor, __ksSymSpecies)) return false;
  if (__ksReflectGetProto(expectedCtor) !== __ksTaCtorBase) return false;
  const sp = __ksReflectGopd(__ksTaCtorBase, __ksSymSpecies);
  if (
    sp === undefined ||
    !__ksHasOwnFn(sp, "get") ||
    sp.get !== __ksOrigTaSpeciesGet ||
    typeof __ksOrigTaSpeciesGet !== "function"
  ) {
    return false;
  }
  return true;
}
function __ksCheckTaSetPristine(obj, proto) {
  if (__ksHasOwnFn(obj, "set") || __ksHasOwnFn(proto, "set")) return false;
  const sd = __ksReflectGopd(__ksTaProto, "set");
  if (
    sd === undefined ||
    !__ksHasOwnFn(sd, "value") ||
    sd.value !== __ksOrigTaSet ||
    typeof __ksOrigTaSet !== "function"
  ) {
    return false;
  }
  return true;
}
function __ksPackTaSnapshot(meta, obj, kind, len, bufId, setPristine, subPristine) {
  let mem = getUint32ArrayMemory0();
  const base = __ksScratchBufIdx();
  if (bufId === 0 || base + len * 2 > mem.length) {
    mem[meta + 7] = 0;
    mem[meta + 8] = 0;
    return;
  }
  const f64 = __ksScratchF64();
  if (f64 !== null && f64.length >= len && typeof __ksOrigTaSet === "function") {
    __ksDirectCall(__ksOrigTaSet, f64, obj);
  } else {
    for (let i = 0; i < len; i++) {
      __ksF64Bits[0] = obj[i];
      mem[base + i * 2] = __ksF64Words[0];
      mem[base + i * 2 + 1] = __ksF64Words[1];
    }
  }
  mem = getUint32ArrayMemory0();
  mem[meta + 7] = bufId;
  mem[meta + 8] =
    (kind | (len << 8) | (setPristine ? 0x02000000 : 0) | (subPristine ? 0x04000000 : 0)) >>> 0;
}
function __ksTaBail(meta) {
  const mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 7] = 0;
  mem[meta + 8] = 0;
  mem[meta + 9] = 2;
  return undefined;
}
function __ksTaSetBail(meta) {
  const mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 7] = 0;
  mem[meta + 8] = 0;
  return 2;
}
function __ks_v8_ta_subarray(slot, a0, a1, hasEnd, preSlot, preWeak) {
  slot = slot >>> 0;
  const meta = __ksMetaIdx();
  let mem = getUint32ArrayMemory0();
  mem[meta + 9] = 0;
  mem[meta + 4] = 0;
  let obj;
  let kind = 0;
  let proto = null;
  let buf = null;
  let pristineTa = false;
  try {
    obj = __ksV8Mirror[slot];
    if (__ksCheckPristineTa(obj)) {
      kind = __ksTaKind;
      proto = __ksTaProtoCur;
      buf = __ksTaBufCur;
      pristineTa = true;
      __ksTaScratchClear();
      if (hasEnd !== 2 && !__ksCheckTaSubarrayPristine(obj, kind, proto)) {
        return __ksTaBail(meta);
      }
    } else {
      __ksTaScratchClear();
      if (hasEnd !== 2 || obj === null || typeof obj !== "object" || !__ksArrayBufferIsView(obj)) {
        return __ksTaBail(meta);
      }
    }
  } catch (e) {
    __ksTaScratchClear();
    return __ksTaBail(meta);
  }
  let v;
  try {
    v = hasEnd
      ? __ksDirectCall(__ksOrigTaSubarray, obj, a0, a1)
      : __ksDirectCall(__ksOrigTaSubarray, obj, a0);
  } catch (e) {
    __ksHostVal = e;
    mem = getUint32ArrayMemory0();
    mem[meta + 4] = 1;
    mem[meta + 9] = 3;
    return undefined;
  }
  try {
    const ps = preSlot >>> 0;
    if (ps === __ksPureCtorSlot) __ksPureCtorEpoch = 0;
    __ksV8MirrorGenBump(ps);
    __ksV8Mirror[ps] = v;
    __ksV8MirrorSlots.set(v, ps);
    __ksV8BoaCache.set(v, preWeak);
    let vLen = pristineTa ? __ksDirectCall(__ksTaLengthGet, v) : 0;
    if (vLen !== (vLen | 0) || vLen < 0) vLen = 0;
    if (pristineTa && vLen >= 1 && vLen <= 256) {
      __ksPackTaSnapshot(
        meta,
        v,
        kind,
        vLen,
        __ksBufId(buf),
        __ksCheckTaSetPristine(v, proto),
        __ksCheckTaSubarrayPristine(v, kind, proto),
      );
    } else {
      mem = getUint32ArrayMemory0();
      mem[meta + 7] = 0;
      mem[meta + 8] = 0;
    }
  } catch (e) {
    mem = getUint32ArrayMemory0();
    mem[meta + 7] = 0;
    mem[meta + 8] = 0;
  }
  mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  mem[meta + 9] = 1;
  return v;
}
function __ks_v8_ta_set(dstSlot, srcSlot, offset, hasOffset) {
  dstSlot = dstSlot >>> 0;
  srcSlot = srcSlot >>> 0;
  const meta = __ksMetaIdx();
  let mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  let dst;
  let dstKind = 0;
  let dstProto = null;
  let dstBuf = null;
  let src;
  try {
    dst = __ksV8Mirror[dstSlot];
    if (!__ksCheckPristineTa(dst)) {
      __ksTaScratchClear();
      return __ksTaSetBail(meta);
    }
    dstKind = __ksTaKind;
    dstProto = __ksTaProtoCur;
    dstBuf = __ksTaBufCur;
    __ksTaScratchClear();
    if (!__ksCheckTaSetPristine(dst, dstProto)) {
      return __ksTaSetBail(meta);
    }
    src = __ksV8Mirror[srcSlot];
    if (!__ksCheckPristineTa(src)) {
      __ksTaScratchClear();
      return __ksTaSetBail(meta);
    }
    __ksTaScratchClear();
  } catch (e) {
    __ksTaScratchClear();
    return __ksTaSetBail(meta);
  }
  let dstLen = 0;
  try {
    dstLen = __ksDirectCall(__ksTaLengthGet, dst);
    if (dstLen !== (dstLen | 0) || dstLen < 0) dstLen = 0;
  } catch (e) {
    return __ksTaSetBail(meta);
  }
  try {
    if (hasOffset) __ksDirectCall(__ksOrigTaSet, dst, src, offset);
    else __ksDirectCall(__ksOrigTaSet, dst, src);
  } catch (e) {
    __ksHostVal = e;
    mem = getUint32ArrayMemory0();
    mem[meta + 4] = 1;
    return 3;
  }
  try {
    if (dstLen >= 1 && dstLen <= 256) {
      __ksPackTaSnapshot(
        meta,
        dst,
        dstKind,
        dstLen,
        __ksBufId(dstBuf),
        __ksCheckTaSetPristine(dst, dstProto),
        __ksCheckTaSubarrayPristine(dst, dstKind, dstProto),
      );
    } else {
      mem = getUint32ArrayMemory0();
      mem[meta + 7] = 0;
      mem[meta + 8] = 0;
    }
  } catch (e) {
    mem = getUint32ArrayMemory0();
    mem[meta + 7] = 0;
    mem[meta + 8] = 0;
  }
  mem = getUint32ArrayMemory0();
  mem[meta + 4] = 0;
  return 1;
}
function __ks_v8_index_snapshot(slot) {
  slot = slot >>> 0;
  let meta = 0;
  let mode = 0;
  const fail = function () {
    if (mode === 0) return 0;
    const m = getUint32ArrayMemory0();
    m[meta + 8] = 0;
    m[meta + 7] = 0;
    return __ksNaN;
  };
  try {
    meta = __ksMetaIdx();
    const mem0 = getUint32ArrayMemory0();
    mode = mem0[meta + 9];
    if (mode !== 0) mem0[meta + 9] = 0;
    const obj = __ksV8Mirror[slot];
    if (obj === null || typeof obj !== "object") return fail();
    if (__ksArrayBufferIsView(obj)) {
      let byteLen = 0;
      try {
        byteLen = __ksDirectCall(__ksTaByteLengthGet, obj);
      } catch (e) {
        return fail();
      }
      const proto = __ksReflectGetProto(obj);
      let kind = 0;
      let elemSize = 0;
      if (proto === __ksTaProtoF32) { kind = 1; elemSize = 4; }
      else if (proto === __ksTaProtoI32) { kind = 2; elemSize = 4; }
      else if (proto === __ksTaProtoU8) { kind = 3; elemSize = 1; }
      else if (proto === __ksTaProtoU32) { kind = 4; elemSize = 4; }
      else if (proto === __ksTaProtoF64) { kind = 5; elemSize = 8; }
      else if (proto === __ksTaProtoI8) { kind = 6; elemSize = 1; }
      else if (proto === __ksTaProtoU16) { kind = 7; elemSize = 2; }
      else if (proto === __ksTaProtoI16) { kind = 8; elemSize = 2; }
      else if (proto === __ksTaProtoClamped) { kind = 9; elemSize = 1; }
      else return fail();
      const len = __ksDirectCall(__ksTaLengthGet, obj);
      if (len !== (len | 0) || len < 0) return fail();
      if (mode === 0 && (len < 1 || len > 256 || byteLen < len || byteLen > 1024)) return 0;
      if (mode !== 0 && byteLen !== len * elemSize) return fail();
      const buf = __ksDirectCall(__ksTaBufferGet, obj);
      if (__ksReflectGetProto(buf) !== __ksArrayBufferProto) return fail();
      if (__ksCallMaybe(__ksAbDetachedGet, buf) === true) return fail();
      if (__ksCallMaybe(__ksAbResizableGet, buf) === true) return fail();
      let pristine = false;
      if (
        __ksReflectGetProto(proto) === __ksTaProto &&
        !__ksHasOwnFn(obj, "length") &&
        !__ksHasOwnFn(obj, "byteLength") &&
        !__ksHasOwnFn(obj, "byteOffset") &&
        !__ksHasOwnFn(proto, "length") &&
        !__ksHasOwnFn(proto, "byteLength") &&
        !__ksHasOwnFn(proto, "byteOffset")
      ) {
        const lp = __ksReflectGopd(__ksTaProto, "length");
        const bp = __ksReflectGopd(__ksTaProto, "byteLength");
        const op = __ksReflectGopd(__ksTaProto, "byteOffset");
        pristine =
          lp !== undefined &&
          lp.get === __ksTaLengthGet &&
          bp !== undefined &&
          bp.get === __ksTaByteLengthGet &&
          op !== undefined &&
          op.get === __ksTaByteOffsetGet;
      }
      if (mode !== 0) {
        if (!pristine) return fail();
        const m = getUint32ArrayMemory0();
        if (len >= 1 && len <= 256) {
          m[meta + 7] = __ksBufId(buf);
          m[meta + 8] =
            0x01000000 |
            kind |
            (len << 8) |
            (__ksCheckTaSetPristine(obj, proto) ? 0x02000000 : 0) |
            (__ksCheckTaSubarrayPristine(obj, kind, proto) ? 0x04000000 : 0);
        } else {
          m[meta + 7] = 0;
          m[meta + 8] = 0;
        }
        return mode === 2 ? byteLen : len;
      }
      const bufId = __ksBufId(buf);
      if (bufId === 0) return 0;
      const base = __ksScratchBufIdx();
      const mem = getUint32ArrayMemory0();
      if (base + len * 2 > mem.length) return 0;
      const f64 = __ksScratchF64();
      if (f64 !== null && f64.length >= len) {
        const setFn = __ksScratchF64.setFn;
        if (typeof setFn === "function") {
          __ksDirectCall(setFn, f64, obj);
        } else {
          for (let i = 0; i < len; i++) f64[i] = obj[i];
        }
      } else {
        for (let i = 0; i < len; i++) {
          __ksF64Bits[0] = obj[i];
          mem[base + i * 2] = __ksF64Words[0];
          mem[base + i * 2 + 1] = __ksF64Words[1];
        }
      }
      const mem2 = getUint32ArrayMemory0();
      mem2[meta + 7] = bufId;
      mem2[meta + 8] = pristine
        ? 1 |
          (__ksCheckTaSetPristine(obj, proto) ? 0x02000000 : 0) |
          (__ksCheckTaSubarrayPristine(obj, kind, proto) ? 0x04000000 : 0)
        : 0;
      return kind | (len << 8);
    }
    if (mode !== 0) return fail();
    if (!__ksProxyTrackingActive) return 0;
    if (!__ksArrIsArray(obj)) return 0;
    if (__ksChainUnsafe.has(obj)) return 0;
    if (__ksReflectGetProto(obj) !== __ksArrProto) return 0;
    const lenDesc = __ksReflectGopd(obj, "length");
    if (lenDesc === undefined || !__ksHasOwnFn(lenDesc, "value")) return 0;
    const len = __ksReflectGet(lenDesc, "value");
    if (len !== (len | 0) || len < 1 || len > 128) return 0;
    const first = __ksReflectGopd(obj, 0);
    if (first === undefined || !__ksHasOwnFn(first, "value")) return 0;
    const objectArray = typeof first.value === "object" && first.value !== null;
    if (objectArray && (len > 64 || __ksArrayProtoNumericSetters())) return 0;
    const base = __ksScratchBufIdx();
    const mem = getUint32ArrayMemory0();
    if (base + len * 2 > mem.length) return 0;
    const f64 = __ksScratchF64();
    for (let i = 0; i < len; i++) {
      const d = i === 0 ? first : __ksReflectGopd(obj, i);
      if (d === undefined || !__ksHasOwnFn(d, "value")) return 0;
      const v = __ksReflectGet(d, "value");
      let snapshot = v;
      if (objectArray) {
        if (v === null || typeof v !== "object") return 0;
        snapshot = __ksV8BoaCache.get(v);
        if (!__ksNumberIsSafeInteger(snapshot) || snapshot < 0) return 0;
      } else if (typeof v !== "number" || d.writable !== true) {
        return 0;
      }
      if (f64 !== null && f64.length >= len) {
        f64[i] = snapshot;
      } else {
        __ksF64Bits[0] = snapshot;
        mem[base + i * 2] = __ksF64Words[0];
        mem[base + i * 2 + 1] = __ksF64Words[1];
      }
    }
    const mem2 = getUint32ArrayMemory0();
    mem2[meta + 7] = 0;
    mem2[meta + 8] = 0;
    return (objectArray ? 11 : 10) | (len << 8);
  } catch (e) {
    return fail();
  }
}
function __ks_v8_index_flush(slot, count) {
  slot = slot >>> 0;
  count = count >>> 0;
  if (count > 256) return 0;
  try {
    const obj = __ksV8Mirror[slot];
    if (obj === null || typeof obj !== "object") return 0;
    const base = __ksScratchBufIdx();
    const mem = getUint32ArrayMemory0();
    if (base + count * 2 > mem.length) return 0;
    const f64 = __ksScratchF64();
    if (f64 !== null && f64.length >= count) {
      for (let i = 0; i < count; i++) {
        if (!__ksReflectSet(obj, i, f64[i])) return 0;
      }
    } else {
      for (let i = 0; i < count; i++) {
        __ksF64Words[0] = mem[base + i * 2];
        __ksF64Words[1] = mem[base + i * 2 + 1];
        if (!__ksReflectSet(obj, i, __ksF64Bits[0])) return 0;
      }
    }
    return 1;
  } catch (e) {
    __ksThrowStash(e);
    return 0;
  }
}
function __ks_v8_ta_writeback(slot, count) {
  slot = slot >>> 0;
  count = count >>> 0;
  if (count > 256) return 0;
  try {
    const obj = __ksV8Mirror[slot];
    if (obj === null || typeof obj !== "object" || !__ksArrayBufferIsView(obj)) return 0;
    const buf = __ksDirectCall(__ksTaBufferGet, obj);
    if (__ksCallMaybe(__ksAbDetachedGet, buf) === true) return 0;
    const base = __ksScratchBufIdx();
    const mem = getUint32ArrayMemory0();
    if (base + count * 2 > mem.length) return 0;
    const f64 = __ksScratchF64();
    if (f64 !== null && f64.length >= count) {
      const setFn = __ksScratchF64.setFn;
      const objLen = __ksDirectCall(__ksTaLengthGet, obj);
      if (typeof setFn === "function" && objLen >= count) {
        const src = __ksDirectCall(__ksTaSubarray, f64, 0, count);
        __ksDirectCall(setFn, obj, src);
      } else {
        for (let i = 0; i < count; i++) obj[i] = f64[i];
      }
    } else {
      for (let i = 0; i < count; i++) {
        __ksF64Words[0] = mem[base + i * 2];
        __ksF64Words[1] = mem[base + i * 2 + 1];
        obj[i] = __ksF64Bits[0];
      }
    }
    return 1;
  } catch (e) {
    __ksThrowStash(e);
    return 0;
  }
}
function __ks_v8_arr_writeback(slot, count) {
  slot = slot >>> 0;
  count = count >>> 0;
  if (count > 128) return 0;
  try {
    const obj = __ksV8Mirror[slot];
    if (obj === null || typeof obj !== "object") return 0;
    const base = __ksScratchBufIdx();
    const mem = getUint32ArrayMemory0();
    if (base + count * 2 > mem.length) return 0;
    const f64 = __ksScratchF64();
    if (f64 !== null && f64.length >= count) {
      for (let i = 0; i < count; i++) {
        if (!__ksReflectSet(obj, i, f64[i])) return 0;
      }
    } else {
      for (let i = 0; i < count; i++) {
        __ksF64Words[0] = mem[base + i * 2];
        __ksF64Words[1] = mem[base + i * 2 + 1];
        if (!__ksReflectSet(obj, i, __ksF64Bits[0])) return 0;
      }
    }
    return 1;
  } catch (e) {
    __ksThrowStash(e);
    return 0;
  }
}
const __ksEnumKeyEmptyFlag = 0x10000;
function __ks_v8_enum_snapshot(slot) {
  slot = slot >>> 0;
  try {
    if (!__ksProxyTrackingActive) return 0;
    const obj = __ksV8Mirror[slot];
    if (obj === null || typeof obj !== "object") return 0;
    if (__ksChainUnsafe.has(obj)) return 0;
    const proto = __ksReflectGetProto(obj);
    let protoKind = 0;
    if (proto === __ksObjectProto) protoKind = 2;
    else if (proto === null) protoKind = 1;
    else return 0;
    if (__ksObjectKeys(__ksObjectProto).length !== 0) return 0;
    const keys = __ksReflectOwnKeys(obj);
    let n = 0;
    let missing = null;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (typeof k !== "string") continue;
      const d = __ksReflectGopd(obj, k);
      if (d === undefined || d.enumerable !== true) continue;
      if (!__ksHasOwnFn(d, "value") || n >= 64 || k.length > 64) return 0;
      const id = __ksBoaKeyIds.get(k);
      if (id === undefined) {
        if (missing === null) missing = [];
        missing[missing.length] = n;
        missing[missing.length] = k;
        __ksKeysScratch[n] = 0;
      } else {
        __ksKeysScratch[n] = id;
      }
      n++;
    }
    if (missing !== null) {
      const internKey = wasm.ks_bridge_enum_key_intern;
      if (typeof internKey !== "function") return 0;
      for (let i = 0; i < missing.length; i += 2) {
        const at = missing[i];
        const k = missing[i + 1];
        const flag = k.length === 0 ? __ksEnumKeyEmptyFlag : __ksEncodeString(k);
        if (flag === 0) return 0;
        const id = internKey(flag);
        if (typeof id !== "number" || id <= 0) return 0;
        __ksKeysScratch[at] = id;
      }
    }
    const idx = __ksKeysBufIdx();
    const mem = getUint32ArrayMemory0();
    mem[idx] = n;
    for (let i = 0; i < n; i++) mem[idx + 1 + i] = __ksKeysScratch[i];
    return protoKind;
  } catch (e) {
    return 0;
  }
}
let __ksKeyBufIdx = -1;
function __ksKeysBufIdx() {
  let idx = __ksKeyBufIdx;
  if (idx < 0) {
    idx = wasm.ks_bridge_key_buf_ptr() >>> 2;
    __ksKeyBufIdx = idx;
  }
  return idx;
}
const __ksKeysScratch = [];
const __ksKeyBufMax = 128;
function __ks_v8_own_enum_keys_buf(obj) {
  try {
    const keys = __ksReflectOwnKeys(obj);
    let n = 0;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (typeof k !== "string") continue;
      const d = __ksReflectGopd(obj, k);
      if (d === undefined || !d.enumerable) continue;
      const id = __ksBoaKeyIds.get(k);
      if (id === undefined || n >= __ksKeyBufMax) return 0;
      __ksKeysScratch[n] = id;
      n++;
    }
    const idx = __ksKeysBufIdx();
    const mem = getUint32ArrayMemory0();
    mem[idx] = n;
    for (let i = 0; i < n; i++) mem[idx + 1 + i] = __ksKeysScratch[i];
    return 1;
  } catch (e) {
    __ksThrowStash(e);
    return -1;
  }
}
function __ks_v8_for_in_keys(slot) {
  try {
    const obj = __ksV8Mirror[slot];
    const keys = __ksReflectOwnKeys(obj);
    const n = keys.length;
    let joined = "";
    let have = false;
    for (let i = 0; i < n; i++) {
      const k = keys[i];
      if (typeof k !== "string") continue;
      if (k === "" || __ksStrIndexOfFn(k, __ksNul) !== -1) return null;
      const d = __ksReflectGopd(obj, k);
      if (d !== undefined && d.enumerable === true) {
        joined = have ? joined + __ksNul + k : k;
        have = true;
      }
    }
    const proto = __ksReflectGetProto(obj);
    if (proto === null) return __ksMark + joined;
    if (proto !== __ksObjectProto) return null;
    if (__ksObjectKeys(__ksObjectProto).length !== 0) return null;
    return __ksMark2 + joined;
  } catch (e) {
    __ksThrowStash(e);
    return undefined;
  }
}
function __ksV8IsEnum(obj, key) {
  const d = __ksReflectGopd(obj, key);
  return d === undefined ? -1 : d.enumerable ? 1 : 0;
}
function __ks_v8_is_enum(obj, key) {
  return __ksV8IsEnum(obj, key);
}
function __ks_v8_is_enum_id(slot, keyId) {
  slot = slot >>> 0;
  keyId = keyId >>> 0;
  try {
    return __ksV8IsEnum(__ksV8Mirror[slot], __ksBoaKeys[keyId]);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ks_v8_is_enum_idx(slot, idx) {
  slot = slot >>> 0;
  idx = idx >>> 0;
  try {
    return __ksV8IsEnum(__ksV8Mirror[slot], idx);
  } catch (e) {
    return __ksThrowRet(e);
  }
}
function __ksV8GopdPack(obj, key) {
  const d = __ksReflectGopd(obj, key);
  if (d === undefined) return null;
  const isAcc = __ksHasOwnFn(d, "get") || __ksHasOwnFn(d, "set");
  const flags = (d.enumerable ? 1 : 0) | (isAcc ? 2 : 0);
  if (isAcc) return [flags, d.get, d.set];
  let value = d.value;
  if (value !== null && typeof value === "object" && __ksLazyLive !== 0) {
    const vh = __ksOurV8.get(value);
    if (vh !== undefined && vh < 0) __ksResolveHandle(value, vh);
  }
  return [flags, value];
}
function __ks_v8_gopd_pack(obj, key) {
  return __ksV8GopdPack(obj, key);
}
function __ks_v8_gopd_pack_id(slot, keyId) {
  try {
    return __ksV8GopdPack(__ksV8Mirror[slot], __ksBoaKeys[keyId]);
  } catch (e) {
    __ksThrowStash(e);
    return undefined;
  }
}
function __ks_v8_gopd_pack_idx(slot, idx) {
  try {
    return __ksV8GopdPack(__ksV8Mirror[slot], idx);
  } catch (e) {
    __ksThrowStash(e);
    return undefined;
  }
}
let __ksArgHandle = 0;
function __ksValTag(v) {
  __ksArgHandle = 0;
  if (v === undefined) return 0;
  if (v === null) return 1;
  const t = typeof v;
  if (t === "boolean") return v ? 3 : 2;
  if (t === "number") return 4;
  if (t === "string") {
    const id = __ksLastStr === v ? __ksLastStrId : __ksStrToId.get(v);
    if (id !== undefined) {
      __ksArgHandle = id;
      return 13;
    }
    return 5;
  }
  if (t === "symbol") return 8;
  if (t === "function") {
    let h = __ksOurV8.get(v);
    if (h !== undefined) {
      if (h < 0) h = __ksResolveHandle(v, h);
      __ksArgHandle = h;
      return 10;
    }
    // TargetHandles and V8BoaCache hold only object shells and objects.
    h = __ksV8FnHandles.get(v);
    if (h !== undefined) {
      __ksArgHandle = h;
      return 12;
    }
    return 6;
  }
  if (t === "object") {
    let h = __ksOurV8.get(v);
    if (h !== undefined) {
      if (h < 0) h = __ksResolveHandle(v, h);
      __ksArgHandle = h;
      return 10;
    }
    h = __ksTargetHandles.get(v);
    if (h !== undefined) {
      if (h < 0) h = __ksResolveHandle(v, h);
      __ksArgHandle = h;
      return 10;
    }
    h = __ksV8BoaCache.get(v);
    if (h !== undefined) {
      __ksArgHandle = h;
      return 11;
    }
    return 7;
  }
  return 9;
}
function __ksScalarTag(tag) {
  return tag <= 4 || (tag >= 10 && tag <= 13);
}
let __ksBridgeTrampShims = null;
function __ks_bridge_tramp_shims() {
  __ksBindRawWasm();
  if (__ksBridgeTrampShims !== null) return __ksBridgeTrampShims;
  const dispatches = [callDispatch, methodDispatch, constructDispatch];
  const keys = [
    ["c0", "c1", "c2", "c3", "c4", "c5", "cv"],
    ["m0", "m1", "m2", "m3", "mv"],
    ["c0", "c1", "c2", "c3"],
  ];
  const desc = __ksObjectCreate(null);
  desc.value = undefined;
  desc.writable = true;
  desc.enumerable = true;
  desc.configurable = true;
  for (let i = 0; i < dispatches.length; i++) {
    for (let j = 0; j < keys[i].length; j++) __ksReflectDefine(dispatches[i], keys[i][j], desc);
  }
  function flushDispatchLeases() {
    if (__ksDirtyLeaseCount !== 0) {
      __ksFlushDirtyLeases();
      if (__ksBoaLeaseLive) __ksFlushBoaLeases();
    }
  }
  function callDispatch(h, t, a) {
    if (__ksLazyLive !== 0) {
      t = __ksWireValue(t);
      for (let i = 0; i < a.length; i++) a[i] = __ksWireValue(a[i]);
    }
    flushDispatchLeases();
    return ks_bridge_call_var(h, t, a);
  }
  function isScalarMiss(r) {
    if (r === r) return false;
    const meta = __ksMetaIdx();
    return (getUint32ArrayMemory0()[meta + 2] & 15) === 10;
  }
  callDispatch.c0 = function (h, t) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, undefined, undefined, undefined, undefined, undefined, 0,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (t === undefined && __ksDirtyLeaseCount === 0) {
      const r = __ksCallS0(h, 0, 0);
      const v = r === r ? r : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    if (__ksDirtyLeaseCount === 0 && t !== null && typeof t === "object") {
      let th = __ksOurV8.get(t);
      if (th === undefined) th = __ksTargetHandles.get(t);
      if (th !== undefined && th < 0) th = __ksResolveHandle(t, th);
      if (th !== undefined) {
        const r = __ksCallS0(h, 10, th);
        if (r === r) {
          if (planRetry) __ksPlanExportAfter(h, 0);
          return r;
        }
        let v;
        if (isScalarMiss(r)) v = __ksV8Ret(ks_bridge_call0(h, 10, th, t));
        else v = __ksV8Ret(r);
        if (planRetry) __ksPlanExportAfter(h, 0);
        return v;
      }
    }
    flushDispatchLeases();
    const tt = t === undefined ? 0 : __ksValTag(t);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? t : 0;
    let r;
    if (__ksScalarTag(tt)) {
      r = __ksCallS0(h, tt, th);
      if (isScalarMiss(r)) {
        r = ks_bridge_call0(h, tt, th, tt === 4 || tt === 13 ? undefined : t);
      }
    } else {
      r = ks_bridge_call0(h, tt, th, tt === 4 || tt === 13 ? undefined : t);
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  callDispatch.c1 = function (h, t, a0) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, a0, undefined, undefined, undefined, undefined, 1,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (t === undefined && typeof a0 === "number" && __ksDirtyLeaseCount === 0) {
      const r = __ksCallS1(h, 64, 0, a0);
      const v = r === r ? r : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    if (t === undefined && __ksDirtyLeaseCount === 0 && typeof a0 === "object" && a0 !== null) {
      let handle = __ksOurV8.get(a0);
      if (handle === undefined) handle = __ksTargetHandles.get(a0);
      if (handle !== undefined && handle < 0) handle = __ksResolveHandle(a0, handle);
      if (handle !== undefined) {
        const r = __ksCallS1(h, 160, 0, handle);
        if (r === r) {
          if (planRetry) __ksPlanExportAfter(h, 0);
          return r;
        }
        let v;
        if (isScalarMiss(r)) v = __ksV8Ret(ks_bridge_call1(h, 160, 0, undefined, handle, a0));
        else v = __ksV8Ret(r);
        if (planRetry) __ksPlanExportAfter(h, 0);
        return v;
      }
    }
    if (
      __ksDirtyLeaseCount === 0 &&
      typeof a0 === "number" &&
      t !== null &&
      typeof t === "object"
    ) {
      let th = __ksOurV8.get(t);
      if (th === undefined) th = __ksTargetHandles.get(t);
      if (th !== undefined && th < 0) th = __ksResolveHandle(t, th);
      if (th !== undefined) {
        const r = __ksCallS1(h, 74, th, a0);
        if (r === r) {
          if (planRetry) __ksPlanExportAfter(h, 0);
          return r;
        }
        let v;
        if (isScalarMiss(r)) v = __ksV8Ret(ks_bridge_call1(h, 74, th, t, a0, undefined));
        else v = __ksV8Ret(r);
        if (planRetry) __ksPlanExportAfter(h, 0);
        return v;
      }
    }
    flushDispatchLeases();
    const tt = t === undefined ? 0 : __ksValTag(t);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? t : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const tags = tt | (t0 << 4);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0)) {
      r = __ksCallS1(h, tags, th, h0);
      if (isScalarMiss(r)) {
        r = ks_bridge_call1(
          h,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : t,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
        );
      }
    } else {
      r = ks_bridge_call1(
        h,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : t,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  callDispatch.c2 = function (h, t, a0, a1) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, a0, a1, undefined, undefined, undefined, 2,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (
      t === undefined &&
      typeof a0 === "number" &&
      typeof a1 === "number" &&
      __ksDirtyLeaseCount === 0
    ) {
      const r = __ksCallS2(h, 1088, 0, a0, a1);
      const v = r === r ? r : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    if (
      t === undefined &&
      __ksDirtyLeaseCount === 0 &&
      typeof a0 === "object" &&
      a0 !== null &&
      typeof a1 === "number"
    ) {
      let handle = __ksOurV8.get(a0);
      if (handle === undefined) handle = __ksTargetHandles.get(a0);
      if (handle !== undefined && handle < 0) handle = __ksResolveHandle(a0, handle);
      if (handle !== undefined) {
        const r = __ksCallS2(h, 1184, 0, handle, a1);
        if (r === r) {
          if (planRetry) __ksPlanExportAfter(h, 0);
          return r;
        }
        let v;
        if (isScalarMiss(r)) {
          v = __ksV8Ret(ks_bridge_call2(h, 1184, 0, undefined, handle, a0, a1, undefined));
        } else {
          v = __ksV8Ret(r);
        }
        if (planRetry) __ksPlanExportAfter(h, 0);
        return v;
      }
    }
    flushDispatchLeases();
    const tt = t === undefined ? 0 : __ksValTag(t);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? t : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const h1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    const tags = tt | (t0 << 4) | (t1 << 8);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0) && __ksScalarTag(t1)) {
      r = __ksCallS2(h, tags, th, h0, h1);
      if (isScalarMiss(r)) {
        r = ks_bridge_call2(
          h,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : t,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
          h1,
          t1 === 4 || t1 === 13 ? undefined : a1,
        );
      }
    } else {
      r = ks_bridge_call2(
        h,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : t,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
        h1,
        t1 === 4 || t1 === 13 ? undefined : a1,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  callDispatch.c3 = function (h, t, a0, a1, a2) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, a0, a1, a2, undefined, undefined, 3,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (
      t === undefined &&
      typeof a0 === "number" &&
      typeof a1 === "number" &&
      typeof a2 === "number" &&
      __ksDirtyLeaseCount === 0
    ) {
      const r = __ksCallS3(h, 17472, 0, a0, a1, a2);
      const v = r === r ? r : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    if (
      t === undefined &&
      typeof a0 === "number" &&
      typeof a1 === "number" &&
      typeof a2 === "string" &&
      __ksDirtyLeaseCount === 0
    ) {
      const id = __ksLastStr === a2 ? __ksLastStrId : __ksStrToId.get(a2);
      if (id !== undefined) {
        const r = __ksCallS3(h, 54336, 0, a0, a1, id);
        const v = r === r ? r : __ksV8Ret(r);
        if (planRetry) __ksPlanExportAfter(h, 0);
        return v;
      }
    }
    flushDispatchLeases();
    const tt = t === undefined ? 0 : __ksValTag(t);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? t : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const h1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    const t2 = typeof a2 === "number" ? 4 : __ksValTag(a2);
    const h2 = t2 >= 10 && t2 <= 13 ? __ksArgHandle : t2 === 4 ? a2 : 0;
    const tags = tt | (t0 << 4) | (t1 << 8) | (t2 << 12);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0) && __ksScalarTag(t1) && __ksScalarTag(t2)) {
      r = __ksCallS3(h, tags, th, h0, h1, h2);
      if (isScalarMiss(r)) {
        r = ks_bridge_call3(
          h,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : t,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
          h1,
          t1 === 4 || t1 === 13 ? undefined : a1,
          h2,
          t2 === 4 || t2 === 13 ? undefined : a2,
        );
      }
    } else {
      r = ks_bridge_call3(
        h,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : t,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
        h1,
        t1 === 4 || t1 === 13 ? undefined : a1,
        h2,
        t2 === 4 || t2 === 13 ? undefined : a2,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  function dispatchMany(h, t, args) {
    if (__ksLazyLive !== 0) t = __ksWireValue(t);
    flushDispatchLeases();
    const tt = __ksValTag(t);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? t : 0;
    let tags = tt;
    let scalar = __ksScalarTag(tt);
    const nums = [0, 0, 0, 0, 0];
    for (let i = 0; i < args.length; i++) {
      const tag = __ksValTag(args[i]);
      nums[i] = tag >= 10 && tag <= 13 ? __ksArgHandle : tag === 4 ? args[i] : 0;
      tags |= tag << (4 * (i + 1));
      scalar = scalar && __ksScalarTag(tag);
    }
    if (scalar) {
      const r = args.length === 4
        ? __ksCallS4(h, tags, th, nums[0], nums[1], nums[2], nums[3])
        : __ksCallS5(h, tags, th, nums[0], nums[1], nums[2], nums[3], nums[4]);
      if (r === r) return r;
      if (!isScalarMiss(r)) return __ksV8Ret(r);
    }
    return callDispatch(h, t, args);
  }
  callDispatch.c4 = function (h, t, a0, a1, a2, a3) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, a0, a1, a2, a3, undefined, 4,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (t === undefined && __ksDirtyLeaseCount === 0 &&
        typeof a0 === "number" && typeof a1 === "number" &&
        typeof a2 === "number" && typeof a3 === "number") {
      const r = __ksCallS4(h, 0x44440, 0, a0, a1, a2, a3);
      if (r === r) {
        if (planRetry) __ksPlanExportAfter(h, 0);
        return r;
      }
      const v = isScalarMiss(r) ? callDispatch(h, t, [a0, a1, a2, a3]) : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    const v = dispatchMany(h, t, [a0, a1, a2, a3]);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  callDispatch.c5 = function (h, t, a0, a1, a2, a3, a4) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(h);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, 0, false, a0, a1, a2, a3, a4, 5,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(h, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (t === undefined && __ksDirtyLeaseCount === 0 &&
        typeof a0 === "number" && typeof a1 === "number" &&
        typeof a2 === "number" && typeof a3 === "number" && typeof a4 === "number") {
      const r = __ksCallS5(h, 0x444440, 0, a0, a1, a2, a3, a4);
      if (r === r) {
        if (planRetry) __ksPlanExportAfter(h, 0);
        return r;
      }
      const v = isScalarMiss(r) ? callDispatch(h, t, [a0, a1, a2, a3, a4]) : __ksV8Ret(r);
      if (planRetry) __ksPlanExportAfter(h, 0);
      return v;
    }
    const v = dispatchMany(h, t, [a0, a1, a2, a3, a4]);
    if (planRetry) __ksPlanExportAfter(h, 0);
    return v;
  };
  callDispatch.cv = callDispatch;
  function methodDispatch(fh, rh, a, t) {
    if (__ksLazyLive !== 0) {
      rh = __ksWireThis(t, rh);
      t = __ksWireValue(t);
      for (let i = 0; i < a.length; i++) a[i] = __ksWireValue(a[i]);
    }
    flushDispatchLeases();
    return ks_bridge_method_var(fh, rh, a, t === __ksBridgeGlobal ? undefined : t);
  }
  methodDispatch.m0 = function (fh, rh, t) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(fh);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, rh, true, undefined, undefined, undefined, undefined, undefined, 0,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(fh, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (__ksLazyLive !== 0) {
      rh = __ksWireThis(t, rh);
      t = __ksWireValue(t);
    }
    if (__ksDirtyLeaseCount === 0) {
      if (t === undefined || t === __ksBridgeGlobal) {
        const r = __ksMethodS0(fh, rh, 0, 0);
        if (r === r || !isScalarMiss(r)) {
          const v = r === r ? r : __ksV8Ret(r);
          if (planRetry) __ksPlanExportAfter(fh, rh);
          return v;
        }
      } else if (t !== null && typeof t === "object") {
        const th = __ksOurV8.get(t);
        if (th !== undefined) {
          const r = __ksMethodS0(fh, rh, 10, th);
          if (r === r || !isScalarMiss(r)) {
            const v = r === r ? r : __ksV8Ret(r);
            if (planRetry) __ksPlanExportAfter(fh, rh);
            return v;
          }
        }
      }
    }
    flushDispatchLeases();
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? s : 0;
    let r;
    if (__ksScalarTag(tt)) {
      r = __ksMethodS0(fh, rh, tt, th);
      if (isScalarMiss(r)) {
        r = ks_bridge_method0(fh, rh, tt, th, tt === 4 || tt === 13 ? undefined : s);
      }
    } else {
      r = ks_bridge_method0(fh, rh, tt, th, tt === 4 || tt === 13 ? undefined : s);
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(fh, rh);
    return v;
  };
  methodDispatch.m1 = function (fh, rh, t, a0) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(fh);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, rh, true, a0, undefined, undefined, undefined, undefined, 1,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(fh, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (__ksLazyLive !== 0) {
      rh = __ksWireThis(t, rh);
      t = __ksWireValue(t);
      a0 = __ksWireValue(a0);
    }
    if (__ksDirtyLeaseCount === 0) {
      if (typeof a0 === "number") {
        if (t === undefined || t === __ksBridgeGlobal) {
          const r = __ksMethodS1(fh, rh, 64, 0, a0);
          if (r === r || !isScalarMiss(r)) {
            const v = r === r ? r : __ksV8Ret(r);
            if (planRetry) __ksPlanExportAfter(fh, rh);
            return v;
          }
        } else if (t !== null && typeof t === "object") {
          const th = __ksOurV8.get(t);
          if (th !== undefined) {
            const r = __ksMethodS1(fh, rh, 74, th, a0);
            if (r === r || !isScalarMiss(r)) {
              const v = r === r ? r : __ksV8Ret(r);
              if (planRetry) __ksPlanExportAfter(fh, rh);
              return v;
            }
          }
        }
      } else if (typeof a0 === "string" && (t === undefined || t === __ksBridgeGlobal)) {
        const id = __ksLastStr === a0 ? __ksLastStrId : __ksStrToId.get(a0);
        if (id !== undefined) {
          const r = __ksMethodS1(fh, rh, 208, 0, id);
          if (r === r || !isScalarMiss(r)) {
            const v = r === r ? r : __ksV8Ret(r);
            if (planRetry) __ksPlanExportAfter(fh, rh);
            return v;
          }
        }
      }
    }
    flushDispatchLeases();
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? s : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const tags = tt | (t0 << 4);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0)) {
      r = __ksMethodS1(fh, rh, tags, th, h0);
      if (isScalarMiss(r)) {
        r = ks_bridge_method1(
          fh,
          rh,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : s,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
        );
      }
    } else {
      r = ks_bridge_method1(
        fh,
        rh,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : s,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(fh, rh);
    return v;
  };
  methodDispatch.m2 = function (fh, rh, t, a0, a1) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(fh);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, rh, true, a0, a1, undefined, undefined, undefined, 2,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(fh, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (__ksLazyLive !== 0) {
      rh = __ksWireThis(t, rh);
      t = __ksWireValue(t);
      a0 = __ksWireValue(a0);
      a1 = __ksWireValue(a1);
    }
    if (__ksDirtyLeaseCount === 0 && typeof a0 === "number" && typeof a1 === "number") {
      if (t === undefined || t === __ksBridgeGlobal) {
        const r = __ksMethodS2(fh, rh, 1088, 0, a0, a1);
        if (r === r || !isScalarMiss(r)) {
          const v = r === r ? r : __ksV8Ret(r);
          if (planRetry) __ksPlanExportAfter(fh, rh);
          return v;
        }
      } else if (t !== null && typeof t === "object") {
        const th = __ksOurV8.get(t);
        if (th !== undefined) {
          const r = __ksMethodS2(fh, rh, 1098, th, a0, a1);
          if (r === r || !isScalarMiss(r)) {
            const v = r === r ? r : __ksV8Ret(r);
            if (planRetry) __ksPlanExportAfter(fh, rh);
            return v;
          }
        }
      }
    }
    flushDispatchLeases();
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? s : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const h1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    const tags = tt | (t0 << 4) | (t1 << 8);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0) && __ksScalarTag(t1)) {
      r = __ksMethodS2(fh, rh, tags, th, h0, h1);
      if (isScalarMiss(r)) {
        r = ks_bridge_method2(
          fh,
          rh,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : s,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
          h1,
          t1 === 4 || t1 === 13 ? undefined : a1,
        );
      }
    } else {
      r = ks_bridge_method2(
        fh,
        rh,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : s,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
        h1,
        t1 === 4 || t1 === 13 ? undefined : a1,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(fh, rh);
    return v;
  };
  methodDispatch.m3 = function (fh, rh, t, a0, a1, a2) {
    let planRetry = false;
    if (__ksPlanFnActive || __ksJsPlans.size !== 0) {
      const p = __ksJsPlans.get(fh);
      if (typeof p === "object" && p !== null) {
        const pr = __ksPlanTryFn(
          p, t, rh, true, a0, a1, a2, undefined, undefined, 3,
        );
        if (pr !== __ksPlanBail) return pr;
        if (__ksPlanShouldRetry(p)) planRetry = true;
      } else if (p === undefined) {
        if (__ksPlanFnActive) __ksPlanStore(fh, 1);
      } else if (p === 1) {
        planRetry = true;
      }
    }
    if (__ksLazyLive !== 0) {
      rh = __ksWireThis(t, rh);
      t = __ksWireValue(t);
      a0 = __ksWireValue(a0);
      a1 = __ksWireValue(a1);
      a2 = __ksWireValue(a2);
    }
    if (__ksDirtyLeaseCount === 0 && typeof a0 === "number" && typeof a1 === "number") {
      let tag2 = -1;
      let val2 = 0;
      if (typeof a2 === "number") {
        tag2 = 4;
        val2 = a2;
      } else if (a2 === undefined) {
        tag2 = 0;
      } else if (typeof a2 === "string") {
        const id = __ksLastStr === a2 ? __ksLastStrId : __ksStrToId.get(a2);
        if (id !== undefined) {
          tag2 = 13;
          val2 = id;
        }
      }
      if (tag2 >= 0) {
        const inner = (4 << 4) | (4 << 8) | (tag2 << 12);
        if (t === undefined || t === __ksBridgeGlobal) {
          const r = __ksMethodS3(fh, rh, inner, 0, a0, a1, val2);
          if (r === r || !isScalarMiss(r)) {
            const v = r === r ? r : __ksV8Ret(r);
            if (planRetry) __ksPlanExportAfter(fh, rh);
            return v;
          }
        } else if (t !== null && typeof t === "object") {
          const th = __ksOurV8.get(t);
          if (th !== undefined) {
            const r = __ksMethodS3(fh, rh, 10 | inner, th, a0, a1, val2);
            if (r === r || !isScalarMiss(r)) {
              const v = r === r ? r : __ksV8Ret(r);
              if (planRetry) __ksPlanExportAfter(fh, rh);
              return v;
            }
          }
        }
      }
    }
    flushDispatchLeases();
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const th = tt >= 10 && tt <= 13 ? __ksArgHandle : tt === 4 ? s : 0;
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const h0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const h1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    const t2 = typeof a2 === "number" ? 4 : __ksValTag(a2);
    const h2 = t2 >= 10 && t2 <= 13 ? __ksArgHandle : t2 === 4 ? a2 : 0;
    const tags = tt | (t0 << 4) | (t1 << 8) | (t2 << 12);
    let r;
    if (__ksScalarTag(tt) && __ksScalarTag(t0) && __ksScalarTag(t1) && __ksScalarTag(t2)) {
      r = __ksMethodS3(fh, rh, tags, th, h0, h1, h2);
      if (isScalarMiss(r)) {
        r = ks_bridge_method3(
          fh,
          rh,
          tags,
          th,
          tt === 4 || tt === 13 ? undefined : s,
          h0,
          t0 === 4 || t0 === 13 ? undefined : a0,
          h1,
          t1 === 4 || t1 === 13 ? undefined : a1,
          h2,
          t2 === 4 || t2 === 13 ? undefined : a2,
        );
      }
    } else {
      r = ks_bridge_method3(
        fh,
        rh,
        tags,
        th,
        tt === 4 || tt === 13 ? undefined : s,
        h0,
        t0 === 4 || t0 === 13 ? undefined : a0,
        h1,
        t1 === 4 || t1 === 13 ? undefined : a1,
        h2,
        t2 === 4 || t2 === 13 ? undefined : a2,
      );
    }
    const v = r === r ? r : __ksV8Ret(r);
    if (planRetry) __ksPlanExportAfter(fh, rh);
    return v;
  };
  methodDispatch.mv = methodDispatch;
  function constructDispatch(h, a) {
    switch (a.length) {
      case 0: return constructDispatch.c0(h);
      case 1: return constructDispatch.c1(h, a[0]);
      case 2: return constructDispatch.c2(h, a[0], a[1]);
      case 3: return constructDispatch.c3(h, a[0], a[1], a[2]);
      default: return constructFallback(h, a);
    }
  }
  function constructFallback(h, a) {
    if (__ksLazyLive !== 0) {
      for (let i = 0; i < a.length; i++) a[i] = __ksWireValue(a[i]);
    }
    __ksFlushBoaLeases();
    return ks_bridge_construct_var(h, a);
  }
  constructDispatch.c0 = function (h) {
    const fast = __ksTryCtorPlanFast(h, undefined, undefined, undefined, undefined, undefined, 0);
    if (fast !== __ksPlanBail) return fast;
    const planRetry = __ksCtorPlanRetry;
    if (__ksDirtyLeaseCount === 0) {
      const r = __ksConstructS0(h);
      if (isScalarMiss(r)) {
        const v = constructFallback(h, []);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
      const v = __ksV8Ret(r);
      if (planRetry) __ksCtorPlanExportAfter(h);
      return v;
    }
    flushDispatchLeases();
    const r = __ksConstructS0(h);
    if (isScalarMiss(r)) {
      const v = constructFallback(h, []);
      if (planRetry) __ksCtorPlanExportAfter(h);
      return v;
    }
    const v = __ksV8Ret(r);
    if (planRetry) __ksCtorPlanExportAfter(h);
    return v;
  };
  constructDispatch.c1 = function (h, a0) {
    const fast = __ksTryCtorPlanFast(h, a0, undefined, undefined, undefined, undefined, 1);
    if (fast !== __ksPlanBail) return fast;
    const planRetry = __ksCtorPlanRetry;
    if (typeof a0 === "number" && __ksDirtyLeaseCount === 0) {
      const r = __ksConstructS1(h, 4, a0);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
      const v = constructFallback(h, [a0]);
      if (planRetry) __ksCtorPlanExportAfter(h);
      return v;
    }
    flushDispatchLeases();
    const t0 = __ksValTag(a0);
    const n0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    if (__ksScalarTag(t0)) {
      const r = __ksConstructS1(h, t0, n0);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
    }
    const v = constructFallback(h, [a0]);
    if (planRetry) __ksCtorPlanExportAfter(h);
    return v;
  };
  constructDispatch.c2 = function (h, a0, a1) {
    const fast = __ksTryCtorPlanFast(h, a0, a1, undefined, undefined, undefined, 2);
    if (fast !== __ksPlanBail) return fast;
    const planRetry = __ksCtorPlanRetry;
    if (typeof a0 === "number" && typeof a1 === "number" && __ksDirtyLeaseCount === 0) {
      const r = __ksConstructS2(h, 68, a0, a1);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
      const v = constructFallback(h, [a0, a1]);
      if (planRetry) __ksCtorPlanExportAfter(h);
      return v;
    }
    flushDispatchLeases();
    const t0 = __ksValTag(a0);
    const n0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = __ksValTag(a1);
    const n1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    if (__ksScalarTag(t0) && __ksScalarTag(t1)) {
      const r = __ksConstructS2(h, t0 | (t1 << 4), n0, n1);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
    }
    const v = constructFallback(h, [a0, a1]);
    if (planRetry) __ksCtorPlanExportAfter(h);
    return v;
  };
  constructDispatch.c3 = function (h, a0, a1, a2) {
    const fast = __ksTryCtorPlanFast(h, a0, a1, a2, undefined, undefined, 3);
    if (fast !== __ksPlanBail) return fast;
    const planRetry = __ksCtorPlanRetry;
    if (
      typeof a0 === "number" &&
      typeof a1 === "number" &&
      typeof a2 === "number" &&
      __ksDirtyLeaseCount === 0
    ) {
      const r = __ksConstructS3(h, 1092, a0, a1, a2);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
      const v = constructFallback(h, [a0, a1, a2]);
      if (planRetry) __ksCtorPlanExportAfter(h);
      return v;
    }
    flushDispatchLeases();
    const t0 = __ksValTag(a0);
    const n0 = t0 >= 10 && t0 <= 13 ? __ksArgHandle : t0 === 4 ? a0 : 0;
    const t1 = __ksValTag(a1);
    const n1 = t1 >= 10 && t1 <= 13 ? __ksArgHandle : t1 === 4 ? a1 : 0;
    const t2 = __ksValTag(a2);
    const n2 = t2 >= 10 && t2 <= 13 ? __ksArgHandle : t2 === 4 ? a2 : 0;
    if (__ksScalarTag(t0) && __ksScalarTag(t1) && __ksScalarTag(t2)) {
      const r = __ksConstructS3(h, t0 | (t1 << 4) | (t2 << 8), n0, n1, n2);
      if (!isScalarMiss(r)) {
        const v = __ksV8Ret(r);
        if (planRetry) __ksCtorPlanExportAfter(h);
        return v;
      }
    }
    const v = constructFallback(h, [a0, a1, a2]);
    if (planRetry) __ksCtorPlanExportAfter(h);
    return v;
  };
  __ksBridgeTrampShims = [callDispatch, constructDispatch, methodDispatch];
  return __ksBridgeTrampShims;
}
{
  const proxyDesc = __ksGetOwnPropDesc(globalThis, "Proxy");
  if (proxyDesc && proxyDesc.configurable === true && typeof __ksBridgeGlobal.Proxy === "function") {
    const origProxy = __ksBridgeGlobal.Proxy;
    const origRevocable = __ksReflectGet(origProxy, "revocable");
    const origRevDesc = __ksGetOwnPropDesc(origProxy, "revocable");
    const trackHandler = {
      construct(target, args, newTarget) {
        const p = __ksReflectConstruct(
          target,
          args,
          newTarget === __ksProxyWrapper ? origProxy : newTarget,
        );
        __ksTrackedProxies.add(p);
        __ksMarkChainUnsafe(p);
        return p;
      },
    };
    const wrapper = new origProxy(origProxy, trackHandler);
    __ksProxyWrapper = wrapper;
    const revocable = {
      revocable(target, handlerArg) {
        const res = __ksDirectCall(origRevocable, origProxy, target, handlerArg);
        const rp = __ksReflectGet(res, "proxy");
        __ksTrackedProxies.add(rp);
        __ksMarkChainUnsafe(rp);
        return res;
      },
    }.revocable;
    if (origRevDesc) {
      __ksReflectDefine(wrapper, "revocable", {
        value: revocable,
        writable: origRevDesc.writable === true,
        enumerable: origRevDesc.enumerable === true,
        configurable: origRevDesc.configurable === true,
      });
    }
    __ksReflectDefine(globalThis, "Proxy", {
      value: wrapper,
      writable: true,
      enumerable: false,
      configurable: true,
    });
    __ksProxyTrackingActive = true;
  }
}
`;
    writeFileSync(gluePath, preamble + original);
    console.log("[build-wasm]   prepended direct bridge trampolines");
  }
}

// LEASE-FLUSH-PASS-BEGIN
console.log("[build-wasm] post-pass: flush Boa leases at wasm entries");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// BOA-LEASE-FLUSH-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const prefixes = [
      "ks_eval",
      "ks_call_cdp",
      "ks_run_page_jobs",
      "ks_import",
      "ks_release_frame_realm",
      "ks_spike_boa_await",
      "ks_boa_",
      "ks_cycle_",
    ];
    const exact = new Set(["ks_bridge_pins", "ks_bridge_buffer_bytes"]);
    const excluded = new Set(["ks_import_scripts_literals"]);
    const shouldFlush = (name) =>
      !excluded.has(name) &&
      (exact.has(name) || prefixes.some((prefix) => name.startsWith(prefix)));
    let count = 0;
    const out = original.replace(
      /^export function (ks_[A-Za-z0-9_]+)\(([^)]*)\) \{\n/gm,
      (match, name, args) => {
        if (!shouldFlush(name)) return match;
        count += 1;
        return `export function ${name}(${args}) {\n    __ksFlushBoaLeases();\n`;
      },
    );
    if (count === 0) {
      console.error(
        "[build-wasm] FATAL: expected export function ks_* declarations in glue; " +
          "wasm-bindgen codegen shape may have changed, revisit the lease flush post-pass.",
      );
      process.exit(1);
    }
    writeFileSync(
      gluePath,
      "// BOA-LEASE-FLUSH-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" + out,
    );
    console.log(`[build-wasm]   injected lease flush into ${count} exports`);
  }
}
// LEASE-FLUSH-PASS-END

// BOA-DIRECT-IMPORTS-PASS-BEGIN
console.log("[build-wasm] post-pass: direct Boa bridge imports");
{
  const gluePath = resolve(PKG_DIR, "kitesurf_core.js");
  const original = readFileSync(gluePath, "utf8");
  if (original.includes("// BOA-DIRECT-IMPORTS-MARKER-v1")) {
    console.log("[build-wasm]   marker present; skipping");
  } else {
    const names = [
      "__ks_v8_get_id",
      "__ks_v8_get_id_direct",
      "__ks_v8_get_id_direct_flush",
      "__ks_v8_get_id_lease",
      "__ks_v8_probe_fn_plan",
      "__ks_v8_revalidate_slot",
      "__ks_v8_flush_dirty_batch",
      "__ks_v8_index_snapshot",
      "__ks_v8_index_flush",
      "__ks_v8_ta_writeback",
      "__ks_v8_ta_subarray",
      "__ks_v8_ta_set",
      "__ks_v8_arr_writeback",
      "__ks_v8_enum_snapshot",
      "__ks_v8_instanceof",
      "__ks_v8_has_id",
      "__ks_v8_del_id",
      "__ks_v8_get_proto",
      "__ks_v8_get_idx",
      "__ks_v8_set_id",
      "__ks_v8_set_id_direct",
      "__ks_v8_set_id_str_id",
      "__ks_v8_set_id_str_buf",
      "__ks_v8_set_id_str_buf_direct",
      "__ks_v8_set_idx",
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
      "__ks_v8_call_method0",
      "__ks_v8_call_method_s1",
      "__ks_v8_call_method_s2",
      "__ks_v8_call_method_s3",
      "__ks_v8_call_method_s4",
      "__ks_v8_call_method_s5",
      "__ks_v8_is_enum_id",
      "__ks_v8_is_enum_idx",
      "__ks_boa_lease_flush",
      "__ks_boa_lease_flush_dirty",
      "__ks_v8_hint_reset",
      "__ks_v8_materialize_lazy",
    ];
    const wrapperBody = (name) =>
      `(?:const ret = ${name}\\(([^)]*)\\);\\s*return ret;\\s*|${name}\\(([^)]*)\\);\\s*)`;
    let out = original;
    let rewritten = 0;
    for (const name of names) {
      const key = `__wbg_${name}_[0-9a-f]+`;
      const found = (original.match(new RegExp(`${key}\\s*[:=]\\s*function`, "g")) ?? []).length;
      if (found === 0) continue;
      let hit = 0;
      const prop = new RegExp(
        `(${key}):\\s*function\\(([^)]*)\\)\\s*\\{\\s*${wrapperBody(name)}\\},`,
        "g",
      );
      out = out.replace(prop, (_, propKey) => {
        hit += 1;
        return `${propKey}: ${name},`;
      });
      const assign = new RegExp(
        `(${key})\\s*=\\s*function\\(([^)]*)\\)\\s*\\{\\s*${wrapperBody(name)}\\}\\s*;`,
        "g",
      );
      out = out.replace(assign, (_, propKey) => {
        hit += 1;
        return `${propKey} = ${name};`;
      });
      if (hit !== found) {
        console.error(
          `[build-wasm] FATAL: ${name} has ${found} wrapper(s), rewrote ${hit}; ` +
            "wasm-bindgen codegen shape may have changed, revisit the post-pass.",
        );
        process.exit(1);
      }
      rewritten += hit;
    }
    if (rewritten === 0) {
      console.error(
        "[build-wasm] FATAL: expected __wbg___ks_v8_* bridge imports in glue; " +
          "wasm-bindgen codegen shape may have changed, revisit the post-pass.",
      );
      process.exit(1);
    }
    writeFileSync(
      gluePath,
      "// BOA-DIRECT-IMPORTS-MARKER-v1 — see scripts/build-wasm.mjs post-pass\n" + out,
    );
    console.log(`[build-wasm]   rewired ${rewritten} Boa bridge imports directly`);
  }
}
// BOA-DIRECT-IMPORTS-PASS-END

console.log("[build-wasm] cp kitesurf_core.js → kitesurf_core.glue.js");
copyFileSync(resolve(PKG_DIR, "kitesurf_core.js"), resolve(PKG_DIR, "kitesurf_core.glue.js"));

console.log("[build-wasm] emit kitesurf_core.glue.d.ts");
const glueDts = `// Companion declaration for kitesurf_core.glue.js (verbatim copy of
// the wasm-bindgen JS glue). The Wrangler "Text" rule on **/*.glue.js
// makes the import yield the file's contents as a string, which we
// embed in the eval sandbox's module bundle.
//
// Regenerated by scripts/build-wasm.mjs — don't hand-edit.
declare const value: string;
export default value;
`;
writeFileSync(resolve(PKG_DIR, "kitesurf_core.glue.d.ts"), glueDts);

console.log("[build-wasm] done");
