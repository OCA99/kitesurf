// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { matchesGlob } from "node:path";
import { sampling } from "./compare.mjs";

/** @param {string[]} names @param {string} pattern
 * @returns {string[]} */
export function selectCases(names, pattern = "*") {
  if (!/^[a-z0-9.*?-]+$/.test(pattern)) throw new Error("invalid case glob");
  const selected = names.filter((name) => matchesGlob(name, pattern)).sort();
  if (!selected.length) throw new Error("no matching benchmarks: " + pattern);
  return selected;
}

/** @param {string[]} names @param {string} invocation
 * @returns {object} */
export function mergeReports(names, invocation, quick, read) {
  const { pairCount, confidence } = sampling(quick);
  if (!names.length || new Set(names).size !== names.length)
    throw new Error("expected distinct benchmark names");
  const cases = names.map((name) => {
    const report = read(name);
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
  return { pairCount, confidence, cases };
}
