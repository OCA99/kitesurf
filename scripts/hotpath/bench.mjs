// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { core, run } from "./runner.mjs";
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
if (positionals.length > 1 || values.compare === "" || (values.aa && values.compare !== undefined))
  throw new Error("usage: bench:core [case-glob] [--compare ref | --aa] [--quick] [--json]");
const json = values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json";
const options = {
  profiler,
  filter: positionals[0] ?? "*",
  quick: values.quick,
  json,
  capture: json || values.aa || values.compare !== undefined,
};
if (process.env.HOTPATH_OUTPUT_PATH) {
  throw new Error("Use --json and redirect stdout to save both reports together");
}

if (values.quick) console.error("Smoke test only: do not compare --quick timings");
if (values.aa) {
  const report = calibration(compare(() => run("plain", core, options), values.quick));
  if (json) console.log(JSON.stringify(report));
  else printComparison(report);
} else if (values.compare !== undefined) {
  const root = process.env.BUILD_WORKSPACE_DIRECTORY;
  if (!root) throw new Error("Use pnpm run bench:core to compare a Git revision");
  const candidate = candidateRevision(root);
  const { commit, dir } = await buildBaseline(root, values.compare);
  console.error(`Plain Wasm: ${commit} → ${candidate.commit}${candidate.dirty ? " (dirty)" : ""}`);
  const comparison = compare((side, pair) => {
    console.error(`Pair ${pair}: ${side}`);
    return run("plain", side === "baseline" ? dir : core, options);
  }, values.quick);
  if (json)
    console.log(
      JSON.stringify({ baseline: { ref: values.compare, commit }, candidate, ...comparison }),
    );
  else printComparison(comparison);
} else {
  console.error("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
  const workerdReport = run("plain", core, options);
  console.error("hotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
  const hotpath = run("profile", resolve(core, "hotpath"), options);
  if (json) console.log(JSON.stringify({ workerd: workerdReport, hotpath }));
}
