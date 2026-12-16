// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { resolve } from "node:path";

const profiler = process.argv[2];
const output = execFileSync(
  process.execPath,
  [resolve(import.meta.dirname, "bench.mjs"), profiler, "boa.*", "--json"],
  { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] },
);
const { workerd, hotpath } = JSON.parse(output);

function formatDuration(ns) {
  const value = Number(ns);
  if (!Number.isFinite(value)) return String(ns);
  const units = [
    [1e9, "s"],
    [1e6, "ms"],
    [1e3, "us"],
    [1, "ns"],
  ];
  const [scale, unit] = units.find(([s]) => Math.abs(value) >= s) ?? units[3];
  const scaled = value / scale;
  const magnitude = Math.abs(scaled);
  const decimals = magnitude < 10 ? 2 : magnitude < 100 ? 1 : 0;
  return `${scaled.toFixed(decimals)} ${unit}`;
}

function printTable(rows) {
  const widths = [];
  for (const row of rows) {
    for (let i = 0; i < row.length; i++) {
      widths[i] = Math.max(widths[i] ?? 0, String(row[i] ?? "").length);
    }
  }
  for (const row of rows) {
    const cells = row.map((cell, i) => {
      const text = String(cell ?? "");
      return i + 1 === row.length ? text : text.padEnd(widths[i]);
    });
    console.log("  " + cells.join("  ").trimEnd());
  }
}

function printWorkerd(report) {
  console.log("workerd bench: uninstrumented Wasm (native wall and CPU clocks)");
  const env = report.environment ?? {};
  const environment = [
    env.workerdVersion && `workerd ${env.workerdVersion}`,
    env.buildMode && `${env.buildMode} build`,
    env.v8Version && `V8 ${env.v8Version}`,
    env.cpuModel,
  ].filter(Boolean);
  if (environment.length > 0) console.log(environment.join(", "));
  for (const warning of env.warnings ?? []) console.log("WARNING: " + warning);
  for (const group of report.groups ?? []) {
    console.log("\n" + group.name);
    if (group.error) console.log("  FAILED: " + String(group.error).split("\n")[0]);
    const rows = [["case", "median", "95% CI", "mean", "cpu median", "samples", "notes"]];
    for (const c of group.cases ?? []) {
      if (c.status !== "ok") {
        const note =
          c.status === "skipped" ? "skipped" : "FAILED: " + String(c.error ?? "").split("\n")[0];
        rows.push([c.name, "", "", "", "", "", note]);
        continue;
      }
      const wall = c.wallNs ?? {};
      const cpu = c.cpuNs ?? {};
      const flags = (c.flags ?? []).map((flag) => {
        if (flag === "highVariance") return "high variance";
        if (flag === "atFloor") return "at measurement floor";
        return String(flag);
      });
      rows.push([
        c.name,
        formatDuration(wall.median),
        `${formatDuration(wall.medianLow)} - ${formatDuration(wall.medianHigh)}`,
        formatDuration(wall.mean),
        formatDuration(cpu.median),
        `${(wall.samples ?? []).length} x ${c.iterationsPerSample}`,
        flags.join("; "),
      ]);
    }
    printTable(rows);
  }
}

function printHotpath(report) {
  console.log("\nhotpath: separate instrumented run (inclusive Wasm timings, 1 ms clock)");
  const list = report.functions_timing;
  if (!list) {
    console.log("  (no functions_timing report)");
    return;
  }
  const percentiles = list.percentiles ?? [];
  const header = ["Function", "Calls", "Avg"];
  for (const p of percentiles) header.push(`P${p}`);
  header.push("Total", "% Total");
  const rows = [header];
  for (const entry of list.data ?? []) {
    const row = [entry.name, String(entry.calls), entry.avg];
    for (const p of percentiles) row.push(entry.percentiles?.[`p${p}`] ?? "N/A");
    row.push(entry.total, entry.percent_total);
    rows.push(row);
  }
  printTable(rows);
}

printWorkerd(workerd);
printHotpath(hotpath);

const groups = workerd.groups ?? [];
const cases = groups.flatMap((group) => group.cases ?? []);
const failed = cases.filter((c) => c.status !== "ok");
const groupErrors = groups.filter((group) => group.error);
if (cases.length === 0 || failed.length > 0 || groupErrors.length > 0) {
  for (const c of failed) {
    console.error(`${c.name}: ${c.status}${c.error ? ": " + c.error : ""}`);
  }
  for (const group of groupErrors) console.error(`${group.name}: ${group.error}`);
  if (cases.length === 0) console.error("no boa.* cases ran");
  process.exitCode = 1;
}
