// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { resolve } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { filters } from "./remote.mjs";
import { comparisonInputs, core, run } from "./runner.mjs";
import { compare, outputComparison } from "./compare.mjs";
import { compareRevisions } from "./revision.mjs";

const [profiler, ...args] = process.argv.slice(2);
const { values, positionals } = parseArgs({
  args,
  allowPositionals: true,
  options: {
    aa: { type: "boolean" },
    quick: { type: "boolean" },
    json: { type: "boolean" },
    compare: { type: "string", multiple: true },
  },
});
const paired = values.aa || values.compare !== undefined;
if (
  (!paired && positionals.length > 1) ||
  values.compare?.includes("") ||
  (values.aa && values.compare !== undefined)
)
  throw new Error(
    "usage: bench:core [case-glob | name ...] [--compare ref ... | --aa] [--quick] [--json]",
  );
const json = values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json";
const options = {
  profiler,
  filter: positionals[0] ?? "*",
  quick: values.quick,
  json,
  capture: json || paired,
};
if (process.env.HOTPATH_OUTPUT_PATH) {
  throw new Error("Use --json and redirect stdout to save both reports together");
}

if (values.quick) console.error("Smoke test only: do not compare --quick timings");
if (paired) {
  const selected = filters(positionals);
  const report = await compareRevisions(process.env.BUILD_WORKSPACE_DIRECTORY, values, (dir) =>
    measure(dir ?? core, selected),
  );
  outputComparison(report, json);
} else {
  console.error("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
  const workerdReport = run("plain", core, options);
  console.error("hotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
  const hotpath = run("profile", resolve(core, "hotpath"), options);
  if (json) console.log(JSON.stringify({ workerd: workerdReport, hotpath }));
}

function measure(baseline, selected) {
  const inputs = comparisonInputs(baseline);
  const comparison = compare((side, pair) => {
    console.error(`Pair ${pair}: ${side}`);
    const dir = side === "baseline" ? baseline : core;
    const reports = selected.map((filter) => run("plain", dir, { ...options, filter }));
    const { environment } = reports[0];
    const groups = reports.flatMap((report, i) => {
      if (!isDeepStrictEqual(environment, report.environment))
        throw new Error("benchmark environment changed");
      if (selected.length > 1 && report.groups[0]?.cases[0]?.name !== selected[i]) {
        throw new Error("no matching benchmark: " + selected[i]);
      }
      return report.groups;
    });
    return { environment, groups };
  }, values.quick);
  if (!isDeepStrictEqual(inputs, comparisonInputs(baseline)))
    throw new Error("benchmark inputs changed");
  return { inputs, ...comparison };
}
