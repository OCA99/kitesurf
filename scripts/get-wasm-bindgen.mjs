// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { getPatchedVendorCrates } from "./get-patched-vendor-crates.mjs";

// Keep this aligned with the wasm-bindgen crate version in the root workspace.
export const WASM_BINDGEN_VERSION = "0.2.130";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const TARGET_DIR = resolve(REPO_ROOT, "packages/core/target");
const requireFromScripts = createRequire(import.meta.url);

/** Minifies wasm-bindgen JS glue with esbuild so loaded isolates compile less source.
 * @param {string} rawGlue
 * @returns {string} */
export function minifyWasmGlue(rawGlue) {
  const esbuild = requireFromScripts("../packages/page-script/node_modules/esbuild");
  return esbuild.transformSync(rawGlue, {
    loader: "js",
    format: "esm",
    target: "esnext",
    minify: true,
  }).code;
}

/** Builds scripts/wasm-bindgen on the vendor-patched wasm-bindgen-cli-support, the only CLI
 * that binds what the patched macro and runtime emit. Cargo skips an up-to-date build.
 * @returns {string} */
export function getWasmBindgen() {
  if (process.env.WASM_BINDGEN_BIN) return process.env.WASM_BINDGEN_BIN;
  getPatchedVendorCrates();
  console.log("[wasm-bindgen] cargo build -p kitesurf-wasm-bindgen");
  execFileSync("cargo", ["build", "--release", "--locked", "-p", "kitesurf-wasm-bindgen"], {
    cwd: REPO_ROOT,
    env: { ...process.env, CARGO_TARGET_DIR: TARGET_DIR },
    stdio: "inherit",
  });
  const binary = resolve(TARGET_DIR, "release/kitesurf-wasm-bindgen");
  if (!existsSync(binary)) {
    throw new Error(`expected binary at ${binary} after cargo build`);
  }
  return binary;
}
