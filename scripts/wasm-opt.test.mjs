// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import test from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { BINARYEN_SHA256, BINARYEN_VERSION, getWasmOpt, sha256File } from "./wasm-opt.mjs";

test("sha256File hashes the exact file bytes", () => {
  const dir = mkdtempSync(join(tmpdir(), "wasm-opt-test-"));
  const file = join(dir, "fixture.bin");
  writeFileSync(file, "binaryen");
  assert.equal(
    sha256File(file),
    "332d98ba02b9d778bc0ad5f4e83ed11e213425dfecf5d7aaf42b9adc8d256222",
  );
});

test("the binaryen pin matches MODULE.bazel", () => {
  const module = readFileSync(new URL("../MODULE.bazel", import.meta.url), "utf8");
  const block = module.match(/name = "binaryen_linux_x86_64"[\s\S]*?\n\)/)?.[0] ?? "";
  assert.ok(block.includes(`sha256 = "${BINARYEN_SHA256}"`), block);
  assert.ok(block.includes(`binaryen-version_${BINARYEN_VERSION}`), block);
});

test("getWasmOpt ignores a stale worker-build binaryen cache for an older version", () => {
  const home = mkdtempSync(join(tmpdir(), "wasm-opt-home-"));
  const prevHome = process.env.HOME;
  const prevBin = process.env.WASM_OPT_BIN;
  try {
    const staleDir = join(home, ".cache/worker-build/wasm-opt-x86_64-linux-125/bin");
    mkdirSync(staleDir, { recursive: true });
    const staleBin = join(staleDir, "wasm-opt");
    writeFileSync(staleBin, "");
    process.env.HOME = home;
    delete process.env.WASM_OPT_BIN;
    assert.notEqual(getWasmOpt(), staleBin);

    const currentDir = join(
      home,
      `.cache/worker-build/wasm-opt-x86_64-linux-${BINARYEN_VERSION}/bin`,
    );
    mkdirSync(currentDir, { recursive: true });
    const currentBin = join(currentDir, "wasm-opt");
    writeFileSync(currentBin, "");
    assert.equal(getWasmOpt(), currentBin);
  } finally {
    if (prevHome === undefined) delete process.env.HOME;
    else process.env.HOME = prevHome;
    if (prevBin === undefined) delete process.env.WASM_OPT_BIN;
    else process.env.WASM_OPT_BIN = prevBin;
    rmSync(home, { recursive: true, force: true });
  }
});
