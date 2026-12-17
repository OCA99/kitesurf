// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { dirname, resolve } from "node:path";
import { compare } from "./compare.mjs";
import { comparisonInputs, core, run } from "./runner.mjs";

const [profiler, wasm, filter, invocation, mode] = process.argv.slice(2);
const baseline = dirname(resolve(wasm));
const quick = mode === "quick";
const report = compare(
  (side) =>
    run("plain", side === "baseline" ? baseline : core, { profiler, filter, quick, json: true }),
  quick,
);
if (report.cases.length !== 1 || report.cases[0].name !== filter)
  throw new Error(`expected only ${filter}`);
const inputs = comparisonInputs(baseline);
console.log("HOTPATH_RESULT:" + JSON.stringify({ invocation, inputs, ...report }));
