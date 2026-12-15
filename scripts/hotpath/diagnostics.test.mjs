// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { boaCases } from "./boa-cases.mjs";

const diagnose = (mode, ...args) =>
  JSON.parse(
    execFileSync(
      process.execPath,
      [
        resolve(import.meta.dirname, "diagnose.mjs"),
        process.argv[2],
        mode,
        "--" + mode,
        "--json",
        ...args,
      ],
      { encoding: "utf8" },
    ),
  );

const { cases } = diagnose("counters");
assert.deepEqual(cases.map((c) => c.name).sort(), boaCases.map((c) => c.name).sort());
for (const {
  counts: { context, parse, compile, execute, cleanup },
} of cases) {
  assert(context.intrinsics > 0 && context.objects > 0 && context.allocations > 0);
  assert(parse.lex_calls > 0 && parse.peeks >= parse.slow_peeks);
  assert(parse.binding_visits > 0 && parse.escape_visits > 0 && parse.index_visits > 0);
  assert(compile.identifier_reads >= (compile.read_hits ?? 0));
  assert(compile.instructions > 0 && compile.bytecode_bytes >= compile.packed_bytes);
  assert(compile.registers >= (compile.persistent_registers ?? 0));
  assert(!execute.lex_calls && !execute.instructions);
  assert(cleanup.collections > 0 && cleanup.strong_reclaimed > 0);
}
const repeat = diagnose("counters", "boa.numeric").cases;
assert.equal(repeat.length, 1);
const original = cases.find((c) => c.name === "boa.numeric").counts;
for (const key of ["read_hits", "binding_lookups", "instructions", "packed_bytes"])
  assert.equal(repeat[0].counts.compile[key], original.compile[key]);

const phases = diagnose("phases", "--quick").groups[0].cases;
const names = new Set(phases.map((c) => c.name));
for (const { name } of boaCases) {
  for (const phase of [
    "context",
    "lex",
    "syntax",
    "scope",
    "parse",
    "compile",
    "pack",
    "execute",
    "gc",
    "fresh",
  ])
    assert(names.has(name + "." + phase));
  assert.equal(names.has(name + ".page"), name !== "boa.compile");
}
for (const c of phases) {
  assert.equal(c.status, "ok");
  assert.equal(c.wallNs.samples.length, 5);
  if (!/\.(fresh|page)$/.test(c.name)) assert.equal(Number(c.iterationsPerSample), 1);
}
