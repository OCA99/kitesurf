// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { resolve } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { filters } from "./remote.mjs";
import { comparisonInputs, core, run } from "./runner.mjs";
import { calibration, compare, printComparison } from "./compare.mjs";
import { buildBaseline, candidateRevision } from "./revision.mjs";

const [profiler, ...args] = process.argv.slice(2);
const { values, positionals } = parseArgs({
  args,
  allowPositionals: true,
  options: {
    aa: { type: "boolean" },
    quick: { type: "boolean" },
    json: { type: "boolean" },
    compare: { type: "string" },
  },
});
const paired = values.aa || values.compare !== undefined;
if (
  (!paired && positionals.length > 1) ||
  values.compare === "" ||
  (values.aa && values.compare !== undefined)
)
  throw new Error("usage: bench:core [case-glob] [--compare ref | --aa] [--quick] [--json]");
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
  const root = process.env.BUILD_WORKSPACE_DIRECTORY;
  if (!root && !values.aa) throw new Error("Use pnpm run bench:core to compare a Git revision");
  const candidate = root && candidateRevision(root);
  const base = values.aa ? { dir: core } : await buildBaseline(root, values.compare);
  const baseline = values.aa ? undefined : { ref: values.compare, commit: base.commit };
  if (baseline)
    console.error(
      `Plain Wasm: ${base.commit} → ${candidate.commit}${candidate.dirty ? " (dirty)" : ""}`,
    );
  const inputs = comparisonInputs(base.dir);
  const comparison = compare((side, pair) => {
    console.error(`Pair ${pair}: ${side}`);
    const dir = side === "baseline" ? base.dir : core;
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
  if (!isDeepStrictEqual(inputs, comparisonInputs(base.dir)))
    throw new Error("benchmark inputs changed");
  const report = values.aa ? calibration(comparison) : comparison;
  if (json) console.log(JSON.stringify({ baseline, candidate, inputs, ...report }));
  else printComparison(report);
} else {
  console.error("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
  const workerdReport = run("plain", core, options);
  console.error("hotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
  const hotpath = run("profile", resolve(core, "hotpath"), options);
  if (json) console.log(JSON.stringify({ workerd: workerdReport, hotpath }));
}
