// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { calibration, printComparison } from "./compare.mjs";
import { mergeReports, selectCases } from "./remote.mjs";
import { buildBaseline, candidateRevision } from "./revision.mjs";

const prefix = "//scripts/hotpath:remote_";

function query(...args) {
  return execFileSync("bazel", args, { encoding: "utf8", stdio: ["ignore", "pipe", 2] }).trim();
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
  if (
    Boolean(values.aa) === Boolean(values.compare) ||
    values.compare === "" ||
    positionals.length > 1
  )
    throw new Error(
      "usage: bench:core [case-glob] --remote (--compare ref | --aa) [--quick] [--json]",
    );
  if (process.env.HOTPATH_OUTPUT_PATH) throw new Error("Use --json and redirect stdout");
  const root = process.cwd();
  const candidate = candidateRevision(root);
  const labels = query(
    "query",
    "--noshow_progress",
    `filter("^${prefix}", kind(js_test, //scripts/hotpath:*))`,
  );
  const names = selectCases(
    labels.split("\n").map((label) => label.slice(prefix.length)),
    positionals[0],
  );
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
  // Test output paths survive between runs. Reject files left by a prior run
  // or overwritten by another client before we collect the reports.
  const invocation = randomUUID();
  if (values.quick) console.error("Smoke test only: do not compare --quick timings");
  execFileSync(
    "bazel",
    [
      "test",
      ...config,
      "--strategy=TestRunner=remote",
      "--nocache_test_results",
      "--nozip_undeclared_test_outputs",
      "--test_output=errors",
      "--test_arg=" + invocation,
      "--test_arg=" + (values.quick ? "quick" : "full"),
      ...names.map((name) => prefix + name),
    ],
    { stdio: ["ignore", 2, 2] },
  );

  if (!isDeepStrictEqual(candidateRevision(root), candidate))
    throw new Error("checkout changed while benchmarking");
  const logs = query("info", ...config, "bazel-testlogs");
  const paired = mergeReports(names, invocation, values.quick, (name) => {
    const path = join(logs, "scripts/hotpath/remote_" + name, "test.outputs/report.json");
    return JSON.parse(readFileSync(path, "utf8"));
  });
  const report = values.aa ? calibration(paired) : paired;
  if (values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json")
    console.log(JSON.stringify({ baseline, candidate, ...report }));
  else printComparison(report);
}

const args = process.argv.slice(2);
const target = args.includes("--counters")
  ? "counters"
  : args.includes("--phases")
    ? "phases"
    : "bench";
if (args.includes("--remote")) await remote(args);
else
  execFileSync(
    "bazel",
    ["run", "--run_env=PATH=" + process.env.PATH, "//scripts/hotpath:" + target, "--", ...args],
    { stdio: "inherit" },
  );
