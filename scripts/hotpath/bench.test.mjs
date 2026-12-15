// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { boaCases, registerBoaCases } from "./boa-cases.mjs";

const [selected] = boaCases;
const runs = [];
let setup;
registerBoaCases(
  {
    run(name, _run, options) {
      if (name === selected.name) setup = options.setup;
    },
  },
  {
    ks_eval_sync(source) {
      runs.push(source);
      return selected.expected;
    },
  },
  { profile: false, check: assert.ok },
);
assert.equal(runs.length, 0);
setup();
setup();
assert.deepEqual(runs, [selected.source]);

const smoke = execFileSync(
  process.execPath,
  [
    resolve(import.meta.dirname, "bench.mjs"),
    process.argv[2],
    "boa.numeric",
    "--aa",
    "--quick",
    "--json",
  ],
  { encoding: "utf8" },
);
const { calibration, cases: noise } = JSON.parse(smoke);
assert.equal(calibration, true);
assert.equal(noise.length, 1);
assert.equal(noise[0].name, "boa.numeric");
assert.equal(noise[0].wallNs.pairs.length, 2);

const output = execFileSync(
  process.execPath,
  [resolve(import.meta.dirname, "bench.mjs"), process.argv[2], "*", "--quick", "--json"],
  { encoding: "utf8" },
);
const { workerd, hotpath } = JSON.parse(output);
const cases = workerd.groups[0].cases;
assert.deepEqual(cases.map((c) => c.name).sort(), process.argv.slice(3));
for (const c of cases) {
  assert.equal(c.status, "ok");
  assert.equal(c.wallNs.samples.length, 5);
  assert.equal(c.cpuNs.samples.length, 5);
  if (c.name === "memory.detached") assert(Number.isFinite(c.liveBytesDelta));
  assert(hotpath.functions_timing.data.some((row) => row.name.endsWith(`[${c.name}]`)));
}

const rows = hotpath.functions_timing.data;
const count = (suffix) => rows.find((row) => row.name.endsWith(suffix))?.calls;
assert.equal(count("flush_resolve [layout.initial]"), 5);
assert.equal(count("bounding_rect_for_node [layout.read]"), 5 * 128);
assert.equal(count("bounding_rect_for_node [layout.reflow]"), 5 * 4);
assert.equal(count("eval_page [js.execution]"), 5 * 4);
assert.equal(count("eval_sync_evaluate [boa.numeric]"), 5);
assert.equal(count("drop_node_inner [memory.detached]"), 5 * 32);
assert(
  !rows.some((row) => row.name.includes("build_with") && !row.name.endsWith("[dom.parse]")),
  "setup leaked into profile",
);
