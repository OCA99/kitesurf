// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { compare } from "./compare.mjs";
import { core, run } from "./runner.mjs";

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
writeFileSync(
  join(process.env.TEST_UNDECLARED_OUTPUTS_DIR, "report.json"),
  JSON.stringify({ invocation, ...report }),
);
