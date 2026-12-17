// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import test from "node:test";
import { analyze, calibration, compare } from "./compare.mjs";
import { filters, mergeReports, readReports, selectCases } from "./remote.mjs";

function result(name, ns, flags = []) {
  return { name, status: "ok", flags, wallNs: { median: ns }, cpuNs: { median: ns / 2 } };
}

function report(...cases) {
  return { environment: { workerdVersion: "test" }, groups: [{ cases }] };
}

test("pairs alternate order and match by case, not position", () => {
  const order = [];
  const comparison = compare((side, pair) => {
    order.push(side);
    const n = 100 * pair;
    return side === "baseline"
      ? report(result("a", n), result("b", n))
      : report(result("b", n * 1.5), result("a", n * 0.75));
  });
  assert.equal(order.map((s) => s[0]).join(""), "bccbbccbbccb");
  assert.equal(comparison.confidence, 0.96875);
  const [a, b] = comparison.cases;
  assert.equal(a.wallNs.baseline, 350);
  assert.equal(a.wallNs.changePct, -25);
  assert.deepEqual(a.wallNs.intervalPct, [-25, -25]);
  assert.equal(a.wallNs.verdict, "improved");
  assert.equal(b.wallNs.verdict, "regressed");
  assert.equal(b.cpuNs.changePct, 50);
});

test("opposite shifts, zero times and measurements at the floor do not decide a comparison", () => {
  const { cases } = compare((side, pair) =>
    report(
      result("a", side === "baseline" ? 100 : pair === 1 ? 150 : 75, ["highVariance"]),
      result("b", side === "baseline" ? 0 : 100),
      result("c", side === "baseline" ? 100 : 75, pair === 4 ? ["atFloor"] : []),
    ),
  );
  assert.deepEqual(cases[0].wallNs.intervalPct, [-25, 50]);
  assert.deepEqual(cases[0].flags, ["highVariance"]);
  for (const c of cases) assert.equal(c.wallNs.verdict, "inconclusive");
  for (const c of cases.slice(1)) assert.equal(c.wallNs.changePct, null);
});

test("quick runs exercise both orders without claiming confidence", () => {
  const c = compare((side) => report(result("a", side === "baseline" ? 100 : 200)), true);
  assert.equal(c.pairCount, 2);
  assert.equal(c.confidence, null);
  assert.equal(c.cases[0].wallNs.verdict, "smoke");
  assert.equal(c.cases[0].wallNs.intervalPct, null);
});

test("calibration measures absolute noise instead of declaring a winner", () => {
  const paired = compare((side, pair) =>
    report(
      result("a", side === "baseline" ? 100 : pair % 2 ? 75 : 150, ["highVariance"]),
      result("b", 1, ["atFloor"]),
    ),
  );
  const { cases, confidence } = calibration(paired);
  assert.equal(confidence, null);
  assert.equal(cases[0].wallNs.medianAbsPct, 37.5);
  assert.equal(cases[0].cpuNs.maxAbsPct, 50);
  assert.deepEqual(cases[0].flags, ["highVariance"]);
  assert.equal(cases[0].wallNs.pairs.length, 6);
  assert(!("verdict" in cases[0].wallNs));
  assert.equal(cases[1].wallNs.medianAbsPct, null);
  const smoke = calibration(compare(() => report(result("a", 20)), true));
  assert.equal(smoke.cases[0].wallNs.maxAbsPct, null);
});

test("retained bytes stay signed and separate from the latency verdict", () => {
  const reportFor = (liveBytesDelta) =>
    report({ ...result("memory.detached", 40), liveBytesDelta });
  const { cases } = compare((side) => reportFor(side === "baseline" ? -10 : 0));
  assert.deepEqual(cases[0].liveBytesDelta, { baseline: -10, candidate: 0 });
  assert.equal(cases[0].wallNs.verdict, "inconclusive");
  assert.throws(
    () => compare((side) => reportFor(side === "baseline" ? 50 : undefined)),
    /unmatched memory/,
  );
});

test("a pair must use the same environment even on a shared executor", () => {
  assert.throws(
    () =>
      compare((side) => ({
        ...report(result("a", 100)),
        environment: { cpuModel: side },
      })),
    /environment changed/,
  );
});

test("remote filters select whole case names in a stable order", () => {
  const names = ["layout.text", "dom.parse", "layout.flex"];
  assert.deepEqual(filters([]), ["*"]);
  assert.deepEqual(filters(["dom.parse", "boa.class_try", "dom.parse"]), [
    "dom.parse",
    "boa.class_try",
  ]);
  assert.throws(() => filters(["boa.*", "dom.parse"]), /exact case/);
  assert.deepEqual(selectCases(names, "layout.*"), ["layout.flex", "layout.text"]);
  assert.deepEqual(selectCases(names, "*.te?t"), ["layout.text"]);
  assert.deepEqual(selectCases(names, "dom.parse"), ["dom.parse"]);
  assert.equal(selectCases(names).length, 3);
  assert.throws(() => selectCases(names, "layout"), /no matching/);
  assert.throws(() => selectCases(names, "//:other"), /invalid/);
});

test("remote reports keep machine details per case and reject stale or partial results", () => {
  const read = (name) => ({
    ...compare(() => report(result(name, 100)), true),
    invocation: "current",
    inputs: { workload: "same" },
    environment: { cpuModel: name },
  });
  const lines = ["b", "a"].map((name) => "HOTPATH_RESULT:" + JSON.stringify(read(name)));
  const reports = readReports(["Bazel log", ...lines, "PASSED"].join("\n"));
  assert.throws(() => readReports([...lines, ...lines].join("\n")), /duplicate result/);
  const merged = mergeReports(["a", "b"], "current", true, (name) => reports.get(name));
  assert.deepEqual(merged.inputs, { workload: "same" });
  assert.throws(() => mergeReports(["a"], "current", true, () => undefined), /missing result/);
  assert.throws(
    () =>
      mergeReports(["a", "b"], "current", true, (name) => ({
        ...read(name),
        inputs: { workload: name },
      })),
    /inputs changed/,
  );
  assert.deepEqual(
    merged.cases.map((row) => row.environment.cpuModel),
    ["a", "b"],
  );
  assert.equal(merged.confidence, null);
  const bad = /stale or incomplete/;
  assert.throws(() => mergeReports(["a"], "other", true, read), bad);
  assert.throws(() => mergeReports(["a"], "current", false, read), bad);
  assert.throws(() => mergeReports(["a"], "current", true, () => read("b")), bad);
  assert.throws(() => mergeReports(["a", "a"], "current", true, read), /distinct/);
  const partial = read("a");
  partial.cases[0].cpuNs.pairs.pop();
  assert.throws(() => mergeReports(["a"], "current", true, () => partial), bad);
});

test("reject missing, mismatched, failed or malformed cases", () => {
  assert.throws(() => compare(() => report()), /no matching/);
  assert.throws(() => compare((side) => report(result(side, 1))), /unmatched/);
  assert.throws(
    () => compare(() => report({ ...result("a", 1), status: "failed" })),
    /invalid case/,
  );
  assert.throws(() => compare(() => report(result("a", NaN))), /invalid wallNs/);
});

test("speedup inverts the median paired ratio and weights cases equally", () => {
  const reportFor = (side, pair) =>
    report(result("a", side === "baseline" ? 100 : pair % 2 ? 20 : 30), result("b", 1e6));
  const saved = compare(reportFor);
  saved.cases[0].wallNs.changePct = 999;
  const { cases, summary } = analyze(saved);
  assert.equal(cases[0].wallNs.speedup, 4);
  assert.equal(cases[0].wallNs.wins, 6);
  assert.equal(cases[1].wallNs.wins, 0);
  assert.equal(summary.wallNs.geomean, 2);
  assert.deepEqual(summary.cpuNs, { geomean: 2, improved: 1, regressed: 0, inconclusive: 1 });
  assert.deepEqual(summary.confirm, []);
});

test("confirm differing verdicts, not every variance warning", () => {
  const paired = compare((side) =>
    report(
      { ...result("wall", side === "baseline" ? 100 : 125), cpuNs: { median: 90 } },
      result("both", side === "baseline" ? 100 : 50, ["highVariance"]),
    ),
  );
  assert.deepEqual(analyze(paired).summary.confirm, ["wall"]);
});

test("no suite speedup for smoke, calibration or an incomplete set of ratios", () => {
  const run = () => report(result("a", 10), result("b", 50, ["atFloor"]));
  const full = compare(run);
  assert.equal(analyze(full).summary.wallNs.geomean, null);
  assert.equal(analyze(full).cases[1].wallNs.speedup, null);
  assert.equal(analyze(compare(run, true)).summary, undefined);
  assert.equal(analyze(calibration(full)).summary, undefined);
  assert.throws(() => analyze(report(result("a", 100))), /comparison/);
  assert.throws(() => analyze({ ...full, cases: [full.cases[0], full.cases[0]] }), /case/);
  full.cases[1].cpuNs.pairs.pop();
  assert.throws(() => analyze(full), /pairs/);
});

test("multiple baselines stay independent and require the same measured candidate", () => {
  const against = (ref, before) => ({
    baseline: { ref, commit: ref },
    candidate: { commit: "tip", dirty: true },
    inputs: { candidate: { wasm: "tip", glue: "same" }, workload: "suite" },
    ...compare((side) => report(result("a", side === "baseline" ? before : 100))),
  });
  const parent = against("parent", 50);
  const main = against("main", 200);
  const multi = { comparisons: [parent, main] };
  const analyzed = analyze(multi);
  assert.deepEqual(
    analyzed.comparisons.map((r) => r.summary.wallNs.geomean),
    [0.5, 2],
  );
  assert.deepEqual(analyze(analyzed), analyzed);
  main.inputs.candidate.wasm = "other";
  assert.throws(() => analyze(multi), /same candidate/);
  main.inputs.candidate.wasm = "tip";
  main.cases[0].name = "other";
  assert.throws(() => analyze(multi), /same candidate/);
});
