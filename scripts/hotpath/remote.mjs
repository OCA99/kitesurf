// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { matchesGlob } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { sampling } from "./compare.mjs";

/** @param {string[]} args
 * @returns {string[]} */
export function filters(args) {
  if (args.length < 2) return [args[0] ?? "*"];
  if (args.some((name) => !/^[a-z0-9._-]+$/.test(name))) {
    throw new Error("use one glob or multiple exact case names");
  }
  return [...new Set(args)];
}

/** @param {string[]} names @param {string} pattern
 * @returns {string[]} */
export function selectCases(names, pattern = "*") {
  if (!/^[a-z0-9._*?-]+$/.test(pattern)) throw new Error("invalid case glob");
  const selected = names.filter((name) => matchesGlob(name, pattern)).sort();
  if (!selected.length) throw new Error("no matching benchmarks: " + pattern);
  return selected;
}

/** @param {string} output
 * @returns {Map<string, object>} */
export function readReports(output) {
  const reports = new Map();
  for (const line of output.split("\n")) {
    if (!line.startsWith("HOTPATH_RESULT:")) continue;
    const report = JSON.parse(line.slice("HOTPATH_RESULT:".length));
    const name = report.cases[0].name;
    if (reports.has(name)) throw new Error("duplicate result for " + name);
    reports.set(name, report);
  }
  return reports;
}

/** @param {string[]} names @param {string} invocation
 * @returns {object} */
export function mergeReports(names, invocation, quick, read) {
  const { pairCount, confidence } = sampling(quick);
  if (!names.length || new Set(names).size !== names.length)
    throw new Error("expected distinct benchmark names");
  let inputs;
  const cases = names.map((name) => {
    const report = read(name);
    if (!report?.inputs) throw new Error("missing result or inputs for " + name);
    inputs ??= report.inputs;
    if (!isDeepStrictEqual(inputs, report.inputs)) throw new Error("benchmark inputs changed");
    const [row] = report.cases;
    if (
      report.invocation !== invocation ||
      report.cases.length !== 1 ||
      row.name !== name ||
      !report.environment ||
      report.pairCount !== pairCount ||
      report.confidence !== confidence ||
      row.wallNs.pairs.length !== pairCount ||
      row.cpuNs.pairs.length !== pairCount
    )
      throw new Error("stale or incomplete result for " + name);
    return { ...row, environment: report.environment };
  });
  return { pairCount, confidence, inputs, cases };
}
