# Profiling the engine

Prefer [hotpath](https://hotpath.rs) on workerd for engine performance work.
Measure the operation you want to speed up before changing the engine,
then repeat the same workload after the change.

From the repository root, after [development setup](../CONTRIBUTING.md#development-setup):

```bash
pnpm run profile:core
```

Miniflare starts a local workerd on a temporary port. You don't need a
running dev server or an external site. A Rust client uses one Chrome
DevTools Protocol (CDP) connection to load the [article fixture](../packages/engine/test/fixtures-worker/assets/bench-static.html)
ten times. For each document it narrows the body with JavaScript, reads
layout metrics and captures a PNG.

## Match the workload to the change

Check that the default workload exercises the path you want to improve.
For example, it measures a width change followed by a layout read, but
not scrolling or loading a remote stylesheet.

Edit `profile` in [the Rust client](../scripts/hotpath/src/main.rs) to
change the CDP sequence. Each `page.call` records a timing under the method
name, so repeated calls to the same method share a row. For a layout
change, try a different mutation in `Runtime.evaluate`
and check its effect in `Page.getLayoutMetrics`. Keep an assertion that
would fail if the engine skipped the work. If you change the input HTML,
remember that the article fixture is shared with other benchmarks.

Make workload changes **before** recording the baseline. Keep the fixture,
assertions, command order, iteration count and machine the same for both
versions. If you change the workload again, rerun the baseline.

## Compare reports

Pass a positive document count for a longer run. To save a baseline, use
`--silent` to keep pnpm's banner out of the JSON on stdout:

```bash
mkdir -p ~/.cache/kitesurf
HOTPATH_OUTPUT_FORMAT=json pnpm --silent run profile:core 20 > ~/.cache/kitesurf/before.json
```

After the engine change, repeat with `after.json`. With `jq` installed:

```bash
HOTPATH_OUTPUT_FORMAT=json pnpm --silent run profile:core 20 > ~/.cache/kitesurf/after.json
jq -r '.functions_timing.data[] | [input_filename, .name, .calls, .avg, .percentiles.p95] | @tsv' \
  ~/.cache/kitesurf/before.json ~/.cache/kitesurf/after.json
```

Check that both runs succeeded and the call counts match. Compare the
affected method and the whole run: a faster layout read can mean the work
moved into the preceding mutation. Timings include serialization and local
WebSocket traffic. The first document counts, but the Bazel build, workerd
startup and WebSocket connection do not. Repeat runs to gauge variation
before reporting a speedup, especially for tail latency.

The memory line goes to stderr. It shows the highest PageScript Wasm peak
from just after `Page.setDocumentContent` through the screenshot, plus that
document's baseline and growth. Bytes still live after load count toward
the baseline; earlier peaks do not. This is not total process memory and
excludes the engine and renderer isolates.

## Prototype: run a Wasm microbenchmark with hotpath

```bash
pnpm run bench:core --quick
pnpm run bench:core layout.reflow
pnpm --silent run bench:core 'layout.*' --json
```

The Rust driver runs the pinned `workerd bench` twice with the same
[Worker cases](../scripts/hotpath/cases.mjs). Omit the filter to run all
cases. Use `--quick` only to check that the cases work.

| Filter            | Cases                                                                                                                                                                                                                                                                                                                                                                             |
| ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `dom.*`           | `dom.parse` (including disposal), `dom.query`, `dom.query-all`, `dom.scan` (streaming source scan), `dom.id-attr` and `dom.node-info` (short ASCII strings out of Wasm), `dom.set-text-1k` and `dom.set-text-64k` (a long ASCII string into Wasm), `dom.outer-html-bytes` and `dom.outer-html-stream` (serialize and read 1 MiB), `dom.outer-html-chunks` (the chunk reads alone) |
| `style.*`         | `style.cascade` (selector matching), `style.inheritance` (subtree recoloring)                                                                                                                                                                                                                                                                                                     |
| `layout.*`        | `layout.initial`, `layout.read` (clean geometry), `layout.reflow` (width change), `layout.grid`, `layout.flex`, `layout.text` (font size and wrapping)                                                                                                                                                                                                                            |
| `paint.*`         | `paint.record` (clean scene), `paint.scroll`, `paint.dirty` (background change)                                                                                                                                                                                                                                                                                                   |
| `js.*`            | `js.execution` (Boa evaluation), `js.dom-read`, `js.dom-write` (Boa calling the Wasm DOM bindings), `js.bridge-classify` (mixed V8 values into Boa), `js.v8-desc` and `js.boa-desc` (property descriptors across the bridge), `js.str-out-*` (a Boa string to V8, including short fresh ASCII), `js.str-in-*` (a V8 string into Boa), each ASCII, Latin-1 or CJK                  |
| `boa.*`           | [Boa workloads](../scripts/hotpath/boa-cases.mjs), including `boa.numeric`, `boa.crypto`, `boa.compile`, `boa.regexp` and `boa.sort`                                                                                                                                                                                                                                              |
| `memory.detached` | Clone, attach, detach and explicitly drop a subtree. Check that the node count returns to baseline.                                                                                                                                                                                                                                                                               |

Paint cases record scenes, not pixels. The JS cases use the core's Boa
bridge directly, not the full PageScript environment. The `boa.*` cases use
a fresh context per evaluation and profile context creation, parsing,
compilation and execution separately. For
`memory.detached`, `liveBytesDelta` is the median change in live Wasm
bytes after 32 cycles on a primed document. It includes retained allocator
and document state, not just nodes. A positive value alone isn't a leak.

For a normal run:

1. **Measure** the optimized, uninstrumented core. Use workerd's wall and
   thread CPU medians for comparisons. Each sample is the mean per call in
   a batch, not an individual latency. Setup and teardown are untimed.
2. **Attribute** the work on a separate instrumented build. Hotpath rows
   include the case name in brackets. This pass uses fixed batches and
   collects only calls inside the operation, not the setup or teardown.
   Its counts can differ from the calibrated run. A zero duration can mean
   the function completed within a single 1 ms clock tick. Hotpath's
   histogram can display a zero-duration percentile as 1 ns.

`--json` returns both reports under `workerd` and `hotpath`. The benchmark
times direct JS calls into Wasm, not CDP or full browser
startup. Confirm user-visible improvements with `pnpm run profile:core`.

## Diagnose Boa work before comparing speed

```bash
pnpm run bench:core boa.compile --counters
pnpm --silent run bench:core 'boa.*.scope' --phases --json
pnpm run bench:core 'boa.compile.*' --phases --aa
pnpm run bench:core 'boa.*' --aa
```

`--counters` runs each selected source once. It checks the result and reports
nonzero counts for context creation, parsing, compilation, execution and
cleanup (formatting the result, dropping the context and forcing collection).
Use `--json` for `cases[].counts`. Compare the same case and phase, not totals
from different workloads.

- `repeated_peeks` counts consecutive requests at the same source position
  with the same lookahead and line-terminator policy. `lex_calls` includes EOF.
- `binding_visits`, `escape_visits` and `index_visits` count expression
  visits in separate scope passes, not distinct AST nodes. Compare
  `scopes_searched` with `identifier_lookups` to see how far lookup travels.
- `read_hits` and `mutable_hits` are subsets of `identifier_reads` and
  `mutable_reads`. Persistent register requests also count toward `registers`.
  Compare emitted `bytecode_bytes` with `packed_bytes`.
- Allocator requests measure traffic, not live bytes. Strong GC objects
  exclude weak references. Allocation, collection and reclamation counts
  can depend on earlier cases; run a single case for reproducibility.

`--phases` uses workerd's native wall and thread CPU clocks, not hotpath
timestamps. Append a phase to the case name. The runner prepares a fresh
input per isolated sample outside the timer and drops it afterwards.
Automatic GC can still occur inside a measurement.

- `context` constructs a default context. `lex` scans with a fixed division
  goal, not the parser's contextual handling of regular expressions.
- `syntax` builds the AST, `scope` analyzes a prepared AST, and `parse`
  runs the complete script parser. These overlap; don't sum them.
- `compile` builds bytecode from a parsed script, including packing.
  `pack` separately repacks expanded function bodies. `execute` runs
  already compiled code. `gc` forces collection after an untimed evaluation.
- `fresh` and `page` time complete evaluations on the synchronous and
  persistent page paths. They differ in more than context reuse. The
  top-level declarations in `boa.compile` prevent repeated page evaluation.

Counters and phase exports use separate opt-in Wasm builds. Neither changes
the ordinary benchmark target. Use them for attribution, then verify speed
on the uninstrumented comparison and the CDP workload.

## Experiment protocol

1. Name the work you expect to eliminate and the cases it affects. Pick
   at least one independent workload before tuning. Use counters or
   internal probes to check the mechanism, not to claim a speedup.
2. For a small expected gain, measure A/A variation on the same cases
   and host class. Choose your primary metric and confirmation run up
   front. Don't keep sampling until the verdict changes.
3. Compare uninstrumented Wasm directly to the parent to decide whether
   to keep the change. Compare to main separately for cumulative impact.
   Don't multiply speedups from separate runs.
4. Confirm promising gains and suspected regressions with fresh pairs,
   especially when CPU and wall time disagree. Report both runs, including
   inconclusive results. Check the independent workload for regressions.
5. Check relevant correctness tests, memory use and binary size. For
   Boa semantics, check Test262 and exercise the affected Wasm path.
   Repeat the same `profile:core` workload to establish client-visible impact.

## Compare the working tree to Git revisions

```bash
pnpm run bench:core layout.reflow --compare origin/main
pnpm run bench:core boa.class_try boa.aquarium_tdl --compare HEAD
pnpm run bench:core 'layout.*' --compare HEAD^ --compare origin/main
pnpm --silent run bench:core 'layout.*' --compare HEAD --json
```

Use `HEAD` for uncommitted changes or `HEAD^` for the latest commit.
Repeat `--compare` locally or with `--remote` to measure against more
than one baseline. The runner resolves the refs before measuring, then
runs independent comparisons in order. The candidate and workload must
match across comparisons. Each baseline gets fresh candidate measurements;
the runner never pools timings. With multiple refs, JSON wraps the
individual reports in `comparisons`. A single ref keeps the original
report shape. Both formats work with `--report`.

Use a trusted local ref: the first run builds its plain Wasm and bindings
with Bazel in a temporary source tree. No checkout or fetch is needed.
The build cache under `~/.cache/kitesurf/bench-core` holds artifacts keyed
by commit, **not timings**. Both versions use the current cases, fixtures
and workerd. Comparisons and A/A runs build only plain Wasm. Pass one
glob or several exact case names; each exact name runs in a separate
workerd process. JSON `inputs` records SHA-256 hashes of the measured
Wasm and glue on each side and the shared workload (config, cases and
fixtures). A dirty Git revision alone does not identify the binary.

Each case runs in six pairs of fresh workerd processes. The baseline runs
first in odd pairs and second in even pairs. The table shows the median
wall and thread CPU times for each version and the median of the six
paired percentage changes, not the change between the displayed medians.
Negative means faster. A win is a pair in which the candidate took less
time. Speedup is the reciprocal of the median candidate/baseline ratio,
not the median of the reciprocals. The summary gives each case equal
weight in the geometric mean. If a metric hits the measurement floor or
has a zero time, its suite speedup is omitted rather than dropping cases.

Save a paired comparison or A/A run with `--json`. Use `--report` to
recompute the table or JSON from its raw `[baseline, candidate]` pairs,
without running Bazel, checking out a revision or repeating measurements:

```bash
run=~/.cache/kitesurf/layout.json
pnpm --silent run bench:core 'layout.*' --compare HEAD --json > "$run"
pnpm run bench:core --report "$run"
pnpm --silent run bench:core --report "$run" --json
```

For full comparisons, `summary.confirm` lists cases whose wall and CPU
verdicts disagree. Rerun those separately before attributing the change.
This is a suggestion, not another significance test.

The range of the six changes is a 96.875% confidence interval for their
median assuming independent pairs with a common median. It applies to one
metric on one case, not the whole suite. Only a range entirely above
or below zero gives a regression or improvement. A `highVariance` flag
alone does not establish a regression or require a rerun. Results at
the measurement floor are inconclusive. `--quick` runs two pairs to check
the setup and gives no verdict.

Use `--aa` instead of `--compare` to run the same Wasm and bindings on
both sides. The table reports median and maximum absolute paired changes
for wall and CPU time, not a speedup or significance threshold. JSON keeps
the raw pairs. Repeat on the same host class and case before interpreting
small differences. Smoke runs and measurement-floor results omit percentages.

### Run comparisons on Bazelflare

Maintainers on Linux x86-64 with [Bazelflare access](../CONTRIBUTING.md#development-setup)
can run the measurements remotely:

```bash
pnpm run bench:core layout.reflow --compare origin/main --remote
pnpm --silent run bench:core 'layout.*' --compare HEAD --remote --quick --json
```

`--remote` requires `--compare` or `--aa` (plain Wasm only). Both revisions must support the
`bazelflare` build configuration. Bazel can reuse compiled artifacts, but
each invocation reruns the measurements. A failed remote run does not
fall back to local timings.

Each case runs as one test on the default pool, with both versions and
all pairs on the same executor. Different cases can run concurrently on
different machines, so remote JSON puts `environment` under each case
rather than at the top level. On a shared executor, check the noise
before interpreting a small change: repeat `--aa --remote` on the same cases.

## Prototype: time Rust functions inside PageScript Wasm

```bash
pnpm run profile:core:wasm 3
HOTPATH_FOCUS=flush_resolve pnpm run profile:core:wasm 2
```

This runs the same workload with an instrumented core. To add a probe, put
`#[cfg_attr(hotpath_wasm, hotpath::measure)]` on a synchronous function in
`packages/core`. For a wasm-bindgen export, instrument a private helper
instead so the macro doesn't also run during binding generation.

The [Wasm backend](../scripts/hotpath/wasm.rs) uses the
hotpath 0.34 macros and workerd's local `performance.now()` clock. It
buffers up to 4096 completed calls per isolate between memory reads.
The client drains samples on the existing post-load and post-screenshot
memory requests and feeds a [patched collector](../scripts/hotpath/external-timing.patch).
The run fails if the buffer overflows.

Only the page isolate reports internal timings, not the parent engine or
renderer. Durations include nested calls, so don't add them to each other
or to the CDP times. The local clock advances in millisecond steps: a zero
doesn't mean the function did no work. The buffer and probes affect both
time and memory. Use this mode to investigate, then compare performance
with the uninstrumented `pnpm run profile:core`.

## When to use another tool

- **Which part of a CDP call is slow?** Run `pnpm run dev:tracing` and
  `pnpm run dev` separately. Send a `traceparent` header on the CDP
  WebSocket upgrade to the dev server and inspect the spans in
  [Jaeger](http://127.0.0.1:16686).
- **Which Wasm allocations are still live?** Use `pnpm run dev:memprof`
  and [the allocation dump reader](../scripts/memprof.mjs). Don't use
  the instrumented build for timing comparisons.
- **Is one Rust algorithm faster?** A native microbenchmark can isolate it.
  Confirm any engine speedup on workerd: native code skips V8's Wasm
  execution, the isolate boundaries and the CDP client.
