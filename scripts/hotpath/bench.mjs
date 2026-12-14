// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { spawnSync } from "node:child_process";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { compare, median, printComparison } from "./compare.mjs";
import { buildBaseline, candidateRevision } from "./revision.mjs";

const fromServer = createRequire(
  new URL("../../packages/engine-server/server.mjs", import.meta.url),
);
const workerd = createRequire(fromServer.resolve("miniflare"))("workerd").default;
const [profiler, ...args] = process.argv.slice(2);
const { values, positionals } = parseArgs({
  args,
  allowPositionals: true,
  options: { quick: { type: "boolean" }, json: { type: "boolean" }, compare: { type: "string" } },
});
if (positionals.length > 1 || values.compare === "")
  throw new Error("usage: bench:core [case-glob] [--compare ref] [--quick] [--json]");
const json = values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json";
const filter = "core/" + (positionals[0] ?? "*");
const core = resolve(import.meta.dirname, "../../packages/core/pkg");
if (process.env.HOTPATH_OUTPUT_PATH) {
  throw new Error("Use --json and redirect stdout to save both reports together");
}

function run(mode, dir) {
  const capture = json || values.compare !== undefined;
  const flags = ["--import-path", dir];
  if (values.quick) flags.push("--quick");
  if (capture || mode === "profile") flags.push("--format=json");
  const { status, stdout, stderr, error } = spawnSync(
    resolve(profiler),
    [workerd, mode, ...flags, mode + ".capnp", filter],
    {
      cwd: import.meta.dirname,
      env: { ...process.env, HOTPATH_OUTPUT_FORMAT: json ? "json" : "table" },
      stdio: ["ignore", capture ? "pipe" : "inherit", "pipe"],
      encoding: "utf8",
    },
  );
  if (error) throw error;
  const deltas = [];
  for (const line of stderr.trimEnd().split("\n")) {
    const match = /^DETACHED_BYTES:(-?\d+)$/.exec(line);
    if (match) deltas.push(Number(match[1]));
    else if (line) console.error(line);
  }
  if (status !== 0) throw new Error(`workerd benchmark failed (${mode})`);
  const report = capture ? JSON.parse(stdout) : undefined;
  if (mode === "plain") {
    const detached = report?.groups[0].cases.find((c) => c.name === "memory.detached");
    if (detached && detached.wallNs.samples.length !== deltas.length)
      throw new Error("missing detached subtree memory samples");
    if (detached) detached.liveBytesDelta = median(deltas);
    else if (deltas.length)
      console.log(`memory.detached: median live byte change per batch: ${median(deltas)}`);
  }
  return report;
}

if (values.quick) console.error("Smoke test only: do not compare --quick timings");
if (values.compare !== undefined) {
  const root = process.env.BUILD_WORKSPACE_DIRECTORY;
  if (!root) throw new Error("Use pnpm run bench:core to compare a Git revision");
  const candidate = candidateRevision(root);
  const { commit, dir } = buildBaseline(root, values.compare);
  console.error(`Plain Wasm: ${commit} → ${candidate.commit}${candidate.dirty ? " (dirty)" : ""}`);
  const comparison = compare((side, pair) => {
    console.error(`Pair ${pair}: ${side}`);
    return run("plain", side === "baseline" ? dir : core);
  }, values.quick);
  if (json)
    console.log(
      JSON.stringify({ baseline: { ref: values.compare, commit }, candidate, ...comparison }),
    );
  else printComparison(comparison);
} else {
  console.error("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
  const workerdReport = run("plain", core);
  console.error("hotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
  const hotpath = run("profile", resolve(core, "hotpath"));
  if (json) console.log(JSON.stringify({ workerd: workerdReport, hotpath }));
}
