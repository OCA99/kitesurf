// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { isDeepStrictEqual } from "node:util";

/** @param {number[]} xs
 * @returns {number} */
export function median(xs) {
  const sorted = [...xs].sort((a, b) => a - b);
  const mid = sorted.length / 2;
  return (sorted[Math.floor(mid)] + sorted[Math.ceil(mid) - 1]) / 2;
}

function metric(pairs, atFloor, quick) {
  const baseline = median(pairs.map(([before]) => before));
  const candidate = median(pairs.map(([, after]) => after));
  const changes = pairs.map(([before, after]) => 100 * (after / before - 1));
  const valid = !atFloor && pairs.every(([a, b]) => a > 0 && b > 0);
  const changePct = valid ? median(changes) : null;
  // Use independent runs, not the calibrated batches within a run. For six pairs the
  // probability of all differences falling on one side of their median is 2 / 2^6.
  const intervalPct = valid && !quick ? [Math.min(...changes), Math.max(...changes)] : null;
  let verdict = quick ? "smoke" : "inconclusive";
  if (intervalPct && intervalPct[0] > 0) verdict = "regressed";
  if (intervalPct && intervalPct[1] < 0) verdict = "improved";
  return { baseline, candidate, changePct, intervalPct, verdict, pairs };
}

function readCases(report) {
  const cases = report.groups.flatMap((group) => group.cases);
  if (!cases.length) throw new Error("no matching benchmarks");
  const byName = new Map();
  for (const c of cases) {
    if (c.status !== "ok" || byName.has(c.name)) throw new Error(`invalid case: ${c.name}`);
    for (const key of ["wallNs", "cpuNs"]) {
      if (!Number.isFinite(c[key]?.median) || c[key].median < 0) {
        throw new Error(`invalid ${key} median for ${c.name}`);
      }
    }
    byName.set(c.name, c);
  }
  return byName;
}

/** @param {boolean} quick
 * @returns {{pairCount: number, confidence: number | null}} */
export function sampling(quick) {
  const pairCount = quick ? 2 : 6;
  return { pairCount, confidence: quick ? null : 1 - 2 / 2 ** pairCount };
}

/** @param {(side: string, pair: number) => object} run
 * @returns {object} */
export function compare(run, quick) {
  const { pairCount, confidence } = sampling(quick);
  const results = new Map();
  let environment;
  for (let i = 0; i < pairCount; i++) {
    const order = i % 2 ? ["candidate", "baseline"] : ["baseline", "candidate"];
    const pair = {};
    for (const side of order) {
      const report = run(side, i + 1);
      environment ??= report.environment;
      if (!isDeepStrictEqual(environment, report.environment))
        throw new Error("benchmark environment changed between runs");
      pair[side] = readCases(report);
    }
    if (pair.baseline.size !== pair.candidate.size || (i && results.size !== pair.baseline.size)) {
      throw new Error("different benchmark sets");
    }
    for (const [name, base] of pair.baseline) {
      const next = pair.candidate.get(name);
      if (!next || (i && !results.has(name))) throw new Error(`unmatched benchmark: ${name}`);
      const row = results.get(name) ?? { name, wallNs: [], cpuNs: [], flags: new Set() };
      for (const flag of [...(base.flags ?? []), ...(next.flags ?? [])]) row.flags.add(flag);
      for (const key of ["wallNs", "cpuNs"]) row[key].push([base[key].median, next[key].median]);
      if (base.liveBytesDelta !== undefined || next.liveBytesDelta !== undefined) {
        if (!Number.isFinite(base.liveBytesDelta) || !Number.isFinite(next.liveBytesDelta))
          throw new Error("unmatched memory measurements");
        (row.liveBytesDelta ??= []).push([base.liveBytesDelta, next.liveBytesDelta]);
      }
      results.set(name, row);
    }
  }
  const cases = Array.from(results.values(), (row) => ({
    name: row.name,
    wallNs: metric(row.wallNs, row.flags.has("atFloor"), quick),
    cpuNs: metric(row.cpuNs, row.flags.has("atFloor"), quick),
    flags: [...row.flags],
    liveBytesDelta: row.liveBytesDelta?.length
      ? {
          baseline: median(row.liveBytesDelta.map(([b]) => b)),
          candidate: median(row.liveBytesDelta.map(([, c]) => c)),
        }
      : undefined,
  }));
  return { environment, pairCount, confidence, cases };
}

function noise(metric, quick) {
  const { pairs } = metric;
  const changes = pairs.map(([a, b]) => Math.abs(100 * (b / a - 1)));
  const valid = !quick && metric.changePct !== null;
  return {
    medianAbsPct: valid ? median(changes) : null,
    maxAbsPct: valid ? Math.max(...changes) : null,
    pairs,
  };
}

/** @param {object} report
 * @returns {object} */
export function calibration(report) {
  const quick = report.confidence === null;
  const cases = report.cases.map(({ name, wallNs, cpuNs, flags, environment }) => ({
    name,
    wallNs: noise(wallNs, quick),
    cpuNs: noise(cpuNs, quick),
    flags,
    environment,
  }));
  return { ...report, calibration: true, confidence: null, quick, cases };
}

function time(ns) {
  if (ns < 1000) return ns.toFixed(1) + " ns";
  if (ns < 1e6) return (ns / 1000).toFixed(2) + " µs";
  return (ns / 1e6).toFixed(2) + " ms";
}

const pct = (n) => (n == null ? "—" : (n > 0 ? "+" : "") + n.toFixed(1) + "%");

/** @param {object} report
 * @returns {void} */
export function printComparison(report) {
  if (report.calibration) {
    console.log(`A/A, ${report.pairCount} pairs of the same Wasm (absolute changes)`);
    console.log("Case                  Wall median   Wall max   CPU median    CPU max");
    for (const { name, wallNs, cpuNs, flags } of report.cases) {
      const values = [wallNs.medianAbsPct, wallNs.maxAbsPct, cpuNs.medianAbsPct, cpuNs.maxAbsPct];
      const columns = values.map((v) => (v == null ? "—" : v.toFixed(2) + "%").padStart(11));
      console.log([name.padEnd(20), ...columns, ...flags].join(" "));
    }
  } else printChanges(report);
  const warnings = new Set(report.environment?.warnings);
  for (const row of report.cases) {
    for (const warning of row.environment?.warnings ?? []) warnings.add(warning);
  }
  for (const warning of warnings) console.error(warning);
}

function printChanges(report) {
  const ci = report.confidence ? `${(report.confidence * 100).toFixed(1)}% CI` : "CI";
  console.log(`Wall time, ${report.pairCount} pairs (negative is faster)`);
  console.log(
    "Case                 Baseline    Candidate    Change    " + ci.padEnd(19) + "Verdict",
  );
  for (const { name, wallNs: m, flags, liveBytesDelta } of report.cases) {
    const range = m.intervalPct ? m.intervalPct.map(pct).join(" to ") : "—";
    console.log(
      [
        name.padEnd(18),
        time(m.baseline).padStart(10),
        time(m.candidate).padStart(12),
        pct(m.changePct).padStart(9),
        "  " + range.padEnd(18),
        m.verdict,
        ...flags,
      ].join(" "),
    );
    if (liveBytesDelta)
      console.log(
        `  Median live byte change per batch: ${liveBytesDelta.baseline} → ${liveBytesDelta.candidate}`,
      );
  }
}
