// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { calibration, compare, printComparison } from "./compare.mjs";
import { core, run } from "./runner.mjs";

const [profiler, mode, ...args] = process.argv.slice(2);
const phases = mode === "phases";
const { values, positionals } = parseArgs({
  args,
  allowPositionals: true,
  options: {
    [mode]: { type: "boolean" },
    json: { type: "boolean" },
    ...(phases ? { quick: { type: "boolean" }, aa: { type: "boolean" } } : {}),
  },
});
if (positionals.length > 1 || process.env.HOTPATH_OUTPUT_PATH)
  throw new Error(`usage: bench:core [case-glob] --${mode} [--json]`);
const json = values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json";
const options = {
  profiler,
  filter: positionals[0] ?? "*",
  quick: values.quick,
  json,
  capture: true,
};
const measure = () => run(mode, resolve(core, mode), options);

function printCounts(cases) {
  for (const { name, counts } of cases) {
    console.log(name);
    for (const [phase, counters] of Object.entries(counts)) {
      console.log("  " + phase);
      for (const [key, value] of Object.entries(counters)) console.log("    " + key + ": " + value);
    }
  }
}

if (values.quick) console.error("Smoke test only: do not compare --quick timings");
if (values.aa) {
  const report = calibration(compare(measure, values.quick));
  if (json) console.log(JSON.stringify(report));
  else printComparison(report);
} else {
  const report = measure();
  if (json) console.log(JSON.stringify(report));
  else if (phases) {
    console.log("Phase                        Median wall    Median CPU");
    for (const c of report.groups[0].cases) {
      const ms = (metric) => (metric.median / 1e6).toFixed(4).padStart(10) + " ms";
      console.log(c.name.padEnd(26), ms(c.wallNs), ms(c.cpuNs), ...(c.flags ?? []));
    }
  } else printCounts(report.cases);
}
