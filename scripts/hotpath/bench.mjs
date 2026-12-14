// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { parseArgs } from "node:util";

const fromServer = createRequire(
  new URL("../../packages/engine-server/server.mjs", import.meta.url),
);
const workerd = createRequire(fromServer.resolve("miniflare"))("workerd").default;
const [profiler, ...args] = process.argv.slice(2);
const { values, positionals } = parseArgs({
  args,
  allowPositionals: true,
  options: { quick: { type: "boolean" }, json: { type: "boolean" } },
});
if (positionals.length > 1) throw new Error("usage: bench:core [case-glob] [--quick] [--json]");
const json = values.json || process.env.HOTPATH_OUTPUT_FORMAT === "json";
const filter = "core/" + (positionals[0] ?? "*");
if (process.env.HOTPATH_OUTPUT_PATH) {
  throw new Error("Use --json and redirect stdout to save both reports together");
}

function run(mode) {
  const flags = values.quick ? ["--quick"] : [];
  if (json || mode === "profile") flags.push("--format=json");
  const result = execFileSync(
    resolve(profiler),
    [workerd, mode, ...flags, mode + ".capnp", filter],
    {
      cwd: import.meta.dirname,
      env: { ...process.env, HOTPATH_OUTPUT_FORMAT: json ? "json" : "table" },
      stdio: ["ignore", json ? "pipe" : "inherit", "inherit"],
      encoding: "utf8",
    },
  );
  return json ? JSON.parse(result) : undefined;
}

if (values.quick) console.error("Smoke test only: do not compare --quick timings");
console.error("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
const workerdReport = run("plain");
console.error("hotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
const hotpath = run("profile");
if (json) console.log(JSON.stringify({ workerd: workerdReport, hotpath }));
