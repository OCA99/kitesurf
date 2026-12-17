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
      "const __ksUint8ArraySet = Uint8Array.prototype.set;\n";
    const VIEW = "cachedUint8ArrayMemory0 = new Uint8Array(wasm.memory.buffer);";
    const COPY = "getUint8ArrayMemory0().set(arg, ptr / 1);";
    if (
      !original.includes(VIEW) ||
      original.indexOf(VIEW) !== original.lastIndexOf(VIEW) ||
      !original.includes(COPY) ||
      original.indexOf(COPY) !== original.lastIndexOf(COPY)
    ) {
      console.error(
        "[build-wasm] FATAL: expected one " +
          JSON.stringify(VIEW) +
          " and one " +
          JSON.stringify(COPY) +
          "; wasm-bindgen's typed-array copy path changed, revisit the post-pass.",
      );
      process.exit(1);
    }
    const replaced = original
      .replace(VIEW, "cachedUint8ArrayMemory0 = new __ksUint8Array(wasm.memory.buffer);")
      .replace(
        COPY,
        "__ksReflectApply(__ksUint8ArraySet, getUint8ArrayMemory0(), [arg, ptr / 1]);",
      );
    writeFileSync(gluePath, preamble + replaced);
    console.log("[build-wasm]   captured Uint8Array + set for passArray8ToWasm0");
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
const __ksBridgeApply = Reflect.apply;
const __ksWmGet = WeakMap.prototype.get;
const __ksWmSet = WeakMap.prototype.set;
const __ksMapGet = Map.prototype.get;
const __ksMapSet = Map.prototype.set;
const __ksReflectOwnKeys = Reflect.ownKeys;
const __ksReflectGopd = Reflect.getOwnPropertyDescriptor;
const __ksArrayJoin = Array.prototype.join;
const __ksStrIndexOf = String.prototype.indexOf;
const __ksHasOwn = Object.prototype.hasOwnProperty;
const __ksFromCharCode = String.fromCharCode;
const __ksNul = __ksBridgeApply(__ksFromCharCode, undefined, [0]);
const __ksMark = __ksBridgeApply(__ksFromCharCode, undefined, [1]);
const __ksReflectGet = Reflect.get;
const __ksReflectSet = Reflect.set;
const __ksReflectDefine = Reflect.defineProperty;
const __ksFnCall = Function.prototype.call;
const __ksFnBind = Function.prototype.bind;
const __ksDirectCall = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksFnCall]);
const __ksWmGetFn = __ksBridgeApply(__ksFnBind, __ksFnCall, [__ksWmGet]);
const __ksTargetHandles = new WeakMap();
const __ksOurV8 = new WeakMap();
const __ksV8BoaCache = new WeakMap();
const __ksV8FnHandles = new WeakMap();
function __ks_bridge_maps() {
  return [__ksTargetHandles, __ksOurV8, __ksV8BoaCache, __ksV8FnHandles];
}
const __ksV8Mirror = [];
const __ksMirrorDesc = { value: undefined, writable: true, enumerable: true, configurable: true };
function __ks_v8_mirror_set(slot, v) {
  __ksMirrorDesc.value = v;
  __ksReflectDefine(__ksV8Mirror, slot, __ksMirrorDesc);
}
function __ks_v8_mirror_del(slot) {
  __ks_v8_mirror_set(slot, undefined);
}
function __ks_v8_mirror_clear() {
  __ksV8Mirror.length = 0;
}
const __ksBoaKeys = [undefined];
const __ksBoaKeyDesc = { value: undefined, writable: true, enumerable: true, configurable: true };
function __ks_v8_key_set(id, key) {
  __ksBoaKeyDesc.value = key;
  __ksReflectDefine(__ksBoaKeys, id, __ksBoaKeyDesc);
}
let __ksHostTag = 0;
let __ksHostHandle = 0;
let __ksHostVal = undefined;
const __ksNaN = 0 / 0;
function __ks_host_ret_tag() {
  return __ksHostTag;
}
function __ks_host_ret_handle() {
  return __ksHostHandle;
}
function __ks_host_take_val() {
  const v = __ksHostVal;
  __ksHostVal = undefined;
  return v;
}
function __ks_host_clear_val() {
  __ksHostVal = undefined;
}
function __ksPackHostRet(v) {
  __ksHostTag = 0;
  __ksHostHandle = 0;
  __ksHostVal = undefined;
  if (v === undefined) return __ksNaN;
  if (v === null) {
    __ksHostTag = 1;
    return __ksNaN;
  }
  const t = typeof v;
  if (t === "boolean") {
    __ksHostTag = v ? 3 : 2;
    return __ksNaN;
  }
  if (t === "number") {
    __ksHostTag = 4;
    return __ksNaN;
  }
  if (t === "object") {
    const weak = __ksWmGetFn(__ksV8BoaCache, v);
    if (weak !== undefined) {
      __ksHostTag = 10;
      __ksHostHandle = weak;
      __ksHostVal = v;
      return __ksNaN;
    }
    const our = __ksWmGetFn(__ksOurV8, v);
    if (our !== undefined) {
      __ksHostTag = 11;
      __ksHostHandle = our;
      return __ksNaN;
    }
    __ksHostTag = 7;
    __ksHostVal = v;
    return __ksNaN;
  }
  if (t === "function") {
    const fn = __ksWmGetFn(__ksV8FnHandles, v);
    if (fn !== undefined) {
      __ksHostTag = 12;
      __ksHostHandle = fn;
      __ksHostVal = v;
      return __ksNaN;
    }
    const our = __ksWmGetFn(__ksOurV8, v);
    if (our !== undefined) {
      __ksHostTag = 11;
      __ksHostHandle = our;
      return __ksNaN;
    }
    __ksHostTag = 6;
    __ksHostVal = v;
    return __ksNaN;
  }
  if (t === "string") {
    __ksHostTag = 5;
    __ksHostVal = v;
    return __ksNaN;
  }
  if (t === "symbol") {
    __ksHostTag = 8;
    __ksHostVal = v;
    return __ksNaN;
  }
  __ksHostTag = 9;
  __ksHostVal = v;
  return __ksNaN;
}
function __ksHostRet(v) {
  __ksHostVal = undefined;
  if (typeof v === "number" && v === v) return v;
  return __ksPackHostRet(v);
}
function __ks_v8_get_id(slot, keyId) {
  return __ksHostRet(__ksReflectGet(__ksV8Mirror[slot], __ksBoaKeys[keyId]));
}
function __ks_v8_get_idx(slot, idx) {
  return __ksHostRet(__ksReflectGet(__ksV8Mirror[slot], idx));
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
    case 13:
      return __ksV8Mirror[num];
    default:
      return undefined;
  }
}
function __ks_v8_set_idx(slot, idx, tag, num) {
  __ksHostVal = undefined;
  return __ksReflectSet(__ksV8Mirror[slot], idx, __ksSetVal(tag, num));
}
function __ks_v8_set_id(slot, keyId, tag, num) {
  __ksHostVal = undefined;
  return __ksReflectSet(__ksV8Mirror[slot], __ksBoaKeys[keyId], __ksSetVal(tag, num));
}
function __ks_v8_set_idx_val(slot, idx, val) {
  __ksHostVal = undefined;
  return __ksReflectSet(__ksV8Mirror[slot], idx, val);
}
function __ks_v8_set_id_val(slot, keyId, val) {
  __ksHostVal = undefined;
  return __ksReflectSet(__ksV8Mirror[slot], __ksBoaKeys[keyId], val);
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
    case 13:
      return __ksV8Mirror[num];
    default:
      return v8;
  }
}
function __ks_v8_call0(fnSlot, tags, thisNum, thisV8) {
  const fn = __ksV8Mirror[fnSlot];
  const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
  return __ksHostRet(__ksDirectCall(fn, thisArg));
}
function __ks_v8_call1(fnSlot, tags, thisNum, thisV8, a0Num, a0V8) {
  const fn = __ksV8Mirror[fnSlot];
  const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
  const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
  return __ksHostRet(__ksDirectCall(fn, thisArg, arg0));
}
function __ks_v8_call2(fnSlot, tags, thisNum, thisV8, a0Num, a0V8, a1Num, a1V8) {
  const fn = __ksV8Mirror[fnSlot];
  const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
  const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
  const arg1 = __ksCallVal((tags >> 8) & 15, a1Num, a1V8);
  return __ksHostRet(__ksDirectCall(fn, thisArg, arg0, arg1));
}
function __ks_v8_call3(fnSlot, tags, thisNum, thisV8, a0Num, a0V8, a1Num, a1V8, a2Num, a2V8) {
  const fn = __ksV8Mirror[fnSlot];
  const thisArg = __ksCallVal(tags & 15, thisNum, thisV8);
  const arg0 = __ksCallVal((tags >> 4) & 15, a0Num, a0V8);
  const arg1 = __ksCallVal((tags >> 8) & 15, a1Num, a1V8);
  const arg2 = __ksCallVal((tags >> 12) & 15, a2Num, a2V8);
  return __ksHostRet(__ksDirectCall(fn, thisArg, arg0, arg1, arg2));
}
const __ksKeyIds = new Map();
let __ksKeyNext = 1;
const __ksKeyMax = 2048;
function __ksInternKey(k) {
  if (typeof k !== "string") return 0;
  const hit = __ksBridgeApply(__ksMapGet, __ksKeyIds, [k]);
  if (hit !== undefined) return hit;
  if (__ksKeyNext <= __ksKeyMax) {
    const id = __ksKeyNext++;
    __ksBridgeApply(__ksMapSet, __ksKeyIds, [k, id]);
    return id | 0x80000000;
  }
  return 0;
}
function __ksBridgeHandle(target, isFn) {
  if (isFn) {
    const h = __ksBridgeApply(__ksWmGet, __ksOurV8, [target]);
    if (h !== undefined) return h;
  }
  return __ksBridgeApply(__ksWmGet, __ksTargetHandles, [target]);
}
function __ksBridgeInherited(recv, handle) {
  if (recv === undefined) return false;
  if (recv === null || (typeof recv !== "object" && typeof recv !== "function")) return true;
  return __ksBridgeApply(__ksWmGet, __ksOurV8, [recv]) !== handle;
}
function __ksBridgeTrapGet(target, key, recv) {
  const isFn = typeof target === "function";
  const handle = __ksBridgeHandle(target, isFn);
  if (handle === undefined) return undefined;
  if (key === "__ks_boa_handle_unwrap_7f2a__") return handle;
  const inherited = __ksBridgeInherited(recv, handle);
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  const flags = (isFn ? 1 : 0) | (inherited ? 2 : 0) | (isNew ? 4 : 0);
  const r = ks_bridge_shim_get(
    handle,
    keyId,
    flags,
    keyId === 0 || isNew ? key : undefined,
    target,
    recv,
  );
  return r === r ? r : ks_bridge_take_ret();
}
function __ksBridgeTrapSet(target, key, val, recv) {
  const isFn = typeof target === "function";
  const handle = __ksBridgeHandle(target, isFn);
  if (handle === undefined) return false;
  const inherited = __ksBridgeInherited(recv, handle);
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  const vt = typeof val === "number" ? 4 : __ksValTag(val);
  const flags = (inherited ? 2 : 0) | (isNew ? 4 : 0) | (vt << 4);
  return ks_bridge_shim_set(
    handle,
    keyId,
    flags,
    vt === 4 ? val : 0,
    vt === 4 ? undefined : val,
    keyId === 0 || isNew ? key : undefined,
    target,
    recv,
  );
}
function __ksBridgeTrapHas(target, key) {
  const isFn = typeof target === "function";
  const handle = __ksBridgeHandle(target, isFn);
  if (handle === undefined) return false;
  if (isFn && key === "prototype") return true;
  const raw = __ksInternKey(key);
  const isNew = (raw & 0x80000000) !== 0;
  const keyId = raw & 0x7fffffff;
  const flags = (isFn ? 1 : 0) | (isNew ? 4 : 0);
  return ks_bridge_shim_has(handle, keyId, flags, keyId === 0 || isNew ? key : undefined, target);
}
let __ksBridgeProxyTraps = null;
function __ks_bridge_proxy_traps() {
  if (__ksBridgeProxyTraps !== null) return __ksBridgeProxyTraps;
  __ksBridgeProxyTraps = [__ksBridgeTrapGet, __ksBridgeTrapSet, __ksBridgeTrapHas];
  return __ksBridgeProxyTraps;
}
function __ks_v8_own_keys_str(obj) {
  const keys = __ksReflectOwnKeys(obj);
  const n = keys.length;
  if (n === 0) return "";
  for (let i = 0; i < n; i++) {
    const k = keys[i];
    if (typeof k !== "string" || __ksBridgeApply(__ksStrIndexOf, k, [__ksNul]) !== -1) {
      return null;
    }
  }
  return __ksMark + __ksBridgeApply(__ksArrayJoin, keys, [__ksNul]);
}
function __ks_v8_is_enum(obj, key) {
  const d = __ksReflectGopd(obj, key);
  return d === undefined ? -1 : d.enumerable ? 1 : 0;
}
function __ks_v8_gopd_pack(obj, key) {
  const d = __ksReflectGopd(obj, key);
  if (d === undefined) return null;
  const isAcc =
    __ksBridgeApply(__ksHasOwn, d, ["get"]) || __ksBridgeApply(__ksHasOwn, d, ["set"]);
  const flags = (d.enumerable ? 1 : 0) | (isAcc ? 2 : 0);
  return isAcc ? [flags, d.get, d.set] : [flags, d.value];
}
function __ksValTag(v) {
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
}
let __ksBridgeTrampShims = null;
function __ks_bridge_tramp_shims() {
  if (__ksBridgeTrampShims !== null) return __ksBridgeTrampShims;
  function callDispatch(h, t, a) {
    return ks_bridge_call_var(h, t, a);
  }
  callDispatch.c0 = function (h, t) {
    const tt = t === undefined ? 0 : __ksValTag(t);
    const r = ks_bridge_call0(h, tt, tt === 4 ? t : 0, tt === 4 ? undefined : t);
    return r === r ? r : ks_bridge_take_ret();
  };
  callDispatch.c1 = function (h, t, a0) {
    const tt = t === undefined ? 0 : __ksValTag(t);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const r = ks_bridge_call1(
      h,
      tt | (t0 << 4),
      tt === 4 ? t : 0,
      tt === 4 ? undefined : t,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  callDispatch.c2 = function (h, t, a0, a1) {
    const tt = t === undefined ? 0 : __ksValTag(t);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const r = ks_bridge_call2(
      h,
      tt | (t0 << 4) | (t1 << 8),
      tt === 4 ? t : 0,
      tt === 4 ? undefined : t,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
      t1 === 4 ? a1 : 0,
      t1 === 4 ? undefined : a1,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  callDispatch.c3 = function (h, t, a0, a1, a2) {
    const tt = t === undefined ? 0 : __ksValTag(t);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const t2 = typeof a2 === "number" ? 4 : __ksValTag(a2);
    const r = ks_bridge_call3(
      h,
      tt | (t0 << 4) | (t1 << 8) | (t2 << 12),
      tt === 4 ? t : 0,
      tt === 4 ? undefined : t,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
      t1 === 4 ? a1 : 0,
      t1 === 4 ? undefined : a1,
      t2 === 4 ? a2 : 0,
      t2 === 4 ? undefined : a2,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  callDispatch.cv = ks_bridge_call_var;
  function methodDispatch(fh, rh, a, t) {
    return ks_bridge_method_var(fh, rh, a, t === __ksBridgeGlobal ? undefined : t);
  }
  methodDispatch.m0 = function (fh, rh, t) {
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const r = ks_bridge_method0(fh, rh, tt, tt === 4 ? s : 0, tt === 4 ? undefined : s);
    return r === r ? r : ks_bridge_take_ret();
  };
  methodDispatch.m1 = function (fh, rh, t, a0) {
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const r = ks_bridge_method1(
      fh,
      rh,
      tt | (t0 << 4),
      tt === 4 ? s : 0,
      tt === 4 ? undefined : s,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  methodDispatch.m2 = function (fh, rh, t, a0, a1) {
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const r = ks_bridge_method2(
      fh,
      rh,
      tt | (t0 << 4) | (t1 << 8),
      tt === 4 ? s : 0,
      tt === 4 ? undefined : s,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
      t1 === 4 ? a1 : 0,
      t1 === 4 ? undefined : a1,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  methodDispatch.m3 = function (fh, rh, t, a0, a1, a2) {
    const s = t === __ksBridgeGlobal ? undefined : t;
    const tt = s === undefined ? 0 : __ksValTag(s);
    const t0 = typeof a0 === "number" ? 4 : __ksValTag(a0);
    const t1 = typeof a1 === "number" ? 4 : __ksValTag(a1);
    const t2 = typeof a2 === "number" ? 4 : __ksValTag(a2);
    const r = ks_bridge_method3(
      fh,
      rh,
      tt | (t0 << 4) | (t1 << 8) | (t2 << 12),
      tt === 4 ? s : 0,
      tt === 4 ? undefined : s,
      t0 === 4 ? a0 : 0,
      t0 === 4 ? undefined : a0,
      t1 === 4 ? a1 : 0,
      t1 === 4 ? undefined : a1,
      t2 === 4 ? a2 : 0,
      t2 === 4 ? undefined : a2,
    );
    return r === r ? r : ks_bridge_take_ret();
  };
  methodDispatch.mv = methodDispatch;
  __ksBridgeTrampShims = [callDispatch, ks_bridge_construct_var, methodDispatch];
  return __ksBridgeTrampShims;
}
`;
    writeFileSync(gluePath, preamble + original);
    console.log("[build-wasm]   prepended direct bridge trampolines");
  }
}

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
