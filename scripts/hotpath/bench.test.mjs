// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";

const output = execFileSync(
  process.execPath,
  [resolve(import.meta.dirname, "bench.mjs"), process.argv[2], "layout.*", "--quick", "--json"],
  { encoding: "utf8" },
);
const { workerd, hotpath } = JSON.parse(output);
const cases = workerd.groups[0].cases;
assert.deepEqual(
  cases.map((c) => c.name),
  ["layout.initial", "layout.read", "layout.reflow"],
);
for (const c of cases) {
  assert.equal(c.status, "ok");
  assert.equal(c.wallNs.samples.length, 5);
  assert.equal(c.cpuNs.samples.length, 5);
}

const rows = hotpath.functions_timing.data;
const count = (suffix) => rows.find((row) => row.name.endsWith(suffix))?.calls;
assert.equal(count("flush_resolve [layout.initial]"), 5);
assert.equal(count("bounding_rect_for_node [layout.read]"), 5 * 128);
assert.equal(count("bounding_rect_for_node [layout.reflow]"), 5 * 4);
assert(!rows.some((row) => row.name.includes("build_with")), "setup leaked into profile");
