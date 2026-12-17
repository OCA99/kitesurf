// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { calibration, outputComparison } from "./compare.mjs";
import { filters, mergeReports, readReports, selectCases } from "./remote.mjs";
import { buildBaseline, candidateRevision } from "./revision.mjs";

const prefix = "//scripts/hotpath:remote_";

function query(...args) {
  try {
    return execFileSync("bazel", args, { encoding: "utf8", stdio: ["ignore", "pipe", 2] }).trim();
  } catch (error) {
    if (error.stdout) console.error(error.stdout);
    throw error;
  }
}

async function remote(args) {
  const { values, positionals } = parseArgs({
    args,
    allowPositionals: true,
    options: {
      remote: { type: "boolean" },
      aa: { type: "boolean" },
      quick: { type: "boolean" },
      json: { type: "boolean" },
      compare: { type: "string" },
    },
  });
  if (Boolean(values.aa) === Boolean(values.compare) || values.compare === "")
    throw new Error(
      "usage: bench:core [case-glob | name ...] --remote (--compare ref | --aa) [--quick] [--json]",
    );
  if (process.env.HOTPATH_OUTPUT_PATH) throw new Error("Use --json and redirect stdout");
  const root = process.cwd();
  const candidate = candidateRevision(root);
  const labels = query(
    "query",
    "--noshow_progress",
    `filter("^${prefix}", kind(js_test, //scripts/hotpath:*))`,
  );
  const available = labels.split("\n").map((label) => label.slice(prefix.length));
  const names = filters(positionals).flatMap((pattern) => selectCases(available, pattern));
  const config = ["--config=bazelflare"];
  let baseline;
  if (values.aa) {
    config.push("--//scripts/hotpath:baseline=//packages/core/pkg:kitesurf_core_bg.wasm");
    console.error("A/A: both sides use the current Wasm and bindings");
  } else {
    const { commit, dir } = await buildBaseline(root, values.compare, true);
    config.push(
      "--inject_repository=bench_baseline=" + dir,
      "--//scripts/hotpath:baseline=@bench_baseline//:core",
    );
    baseline = { ref: values.compare, commit };
    console.error(
      `Plain Wasm: ${commit} → ${candidate.commit}${candidate.dirty ? " (dirty)" : ""}`,
    );
  }
  // Another client can replace bazel-testlogs as soon as the command exits.
  // Collect this invocation's test output directly, before Bazel releases it.
  const invocation = randomUUID();
  if (values.quick) console.error("Smoke test only: do not compare --quick timings");
  const output = query(
    "test",
    ...config,
    "--strategy=TestRunner=remote",
    "--nocache_test_results",
    "--test_output=all",
    "--test_arg=" + invocation,
    "--test_arg=" + (values.quick ? "quick" : "full"),
    ...names.map((name) => prefix + name),
  );

  if (!isDeepStrictEqual(candidateRevision(root), candidate))
    throw new Error("checkout changed while benchmarking");
  const reports = readReports(output);
  const paired = mergeReports(names, invocation, values.quick, (name) => reports.get(name));
  const report = values.aa ? calibration(paired) : paired;
  outputComparison(
    { baseline, candidate, ...report },
    values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json",
  );
}

const args = process.argv.slice(2);
const target = args.includes("--counters")
  ? "counters"
  : args.includes("--phases")
    ? "phases"
    : args.some((arg) => arg === "--aa" || arg === "--compare" || arg.startsWith("--compare="))
      ? "compare"
      : "bench";
if (args.some((arg) => arg === "--report" || arg.startsWith("--report="))) {
  const { values } = parseArgs({
    args,
    options: { report: { type: "string" }, json: { type: "boolean" } },
  });
  outputComparison(
    JSON.parse(readFileSync(values.report, "utf8")),
    values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json",
  );
} else if (args.includes("--remote")) await remote(args);
else
  execFileSync(
    "bazel",
    ["run", "--run_env=PATH=" + process.env.PATH, "//scripts/hotpath:" + target, "--", ...args],
    { stdio: "inherit" },
  );
