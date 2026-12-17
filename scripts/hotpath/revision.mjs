// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { calibration } from "./compare.mjs";

function git(root, ...args) {
  return execFileSync("git", args, { cwd: root, encoding: "utf8" }).trim();
}

function candidateRevision(root) {
  return {
    commit: git(root, "rev-parse", "HEAD"),
    dirty: git(root, "status", "--porcelain").length !== 0,
  };
}

async function build(cwd, args) {
  const child = spawn("bazel", args, { cwd, stdio: ["ignore", 2, 2] });
  const [status] = await once(child, "close");
  return status;
}

/** @param {string} root @param {object} options @param {Function} measure
 * @returns {Promise<object>} */
export async function compareRevisions(root, { aa, compare, remote }, measure) {
  if (!aa && !root) throw new Error("Use pnpm run bench:core to compare a Git revision");
  const candidate = root && candidateRevision(root);
  const run = (dir) => {
    const report = measure(dir);
    if (root && !isDeepStrictEqual(candidateRevision(root), candidate)) {
      throw new Error("checkout changed while benchmarking");
    }
    return { candidate, ...report };
  };
  if (aa) return calibration(run());
  // Resolve every ref before the first build. A branch can move while a
  // comparison is running, but that must not change the requested baselines.
  const baselines = compare.map((ref) => ({
    ref,
    commit: git(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}"),
  }));
  const comparisons = [];
  for (const baseline of baselines) {
    const dir = await buildBaseline(root, baseline.commit, remote);
    console.error(
      `Plain Wasm: ${baseline.commit} → ${candidate.commit}${candidate.dirty ? " (dirty)" : ""}`,
    );
    comparisons.push({ baseline, ...run(dir) });
  }
  return comparisons.length === 1 ? comparisons[0] : { comparisons };
}

async function buildBaseline(root, commit, remote) {
  const cache = join(homedir(), ".cache", "kitesurf", "bench-core", remote ? "bazelflare" : "");
  const dir = join(cache, commit);
  if (existsSync(dir)) return dir;

  // Only the two plain artifacts come from the baseline. Even an old revision
  // without these benchmarks runs today's cases on today's workerd binary.
  mkdirSync(cache, { recursive: true });
  const tmp = mkdtempSync(join(cache, "build-"));
  try {
    const cwd = join(tmp, "source");
    mkdirSync(cwd);
    const archive = join(tmp, "source.tar");
    git(root, "archive", "--output=" + archive, commit);
    execFileSync("tar", ["-xf", archive], { cwd });
    console.error(`Building baseline ${commit} in ${cwd}`);
    const flags = remote
      ? ["--config=bazelflare", "--remote_download_outputs=toplevel"]
      : ["--jobs=3", "--disk_cache=" + join(cache, "actions")];
    const jobs = [
      build(cwd, [
        "--batch",
        "--output_base=" + join(tmp, "output"),
        "build",
        "--lockfile_mode=error",
        ...flags,
        "//packages/core/pkg:pkg",
      ]),
    ];
    if (remote)
      jobs.push(
        build(root, [
          "build",
          "--config=bazelflare",
          "--remote_download_minimal",
          "//packages/core/pkg:wasm_pkg",
        ]),
      );
    const codes = await Promise.all(jobs);
    if (codes[0] !== 0) throw new Error(`baseline build failed for ${commit}`);
    if (remote && codes[1] !== 0) throw new Error("candidate build failed");
    const built = join(tmp, "artifacts");
    mkdirSync(built);
    for (const file of ["kitesurf_core.glue.js", "kitesurf_core_bg.wasm"]) {
      copyFileSync(join(cwd, "bazel-bin/packages/core/pkg", file), join(built, file));
    }
    if (remote) {
      writeFileSync(join(built, "REPO.bazel"), "");
      writeFileSync(
        join(built, "BUILD.bazel"),
        `filegroup(
    name = "core",
    srcs = ["kitesurf_core_bg.wasm"],
    data = ["kitesurf_core.glue.js"],
    visibility = ["//visibility:public"],
)
`,
      );
    }
    try {
      renameSync(built, dir);
    } catch (error) {
      // Two clients can finish the same cold build together. Only complete
      // directories are published, so the first rename wins.
      if (!["EEXIST", "ENOTEMPTY"].includes(error.code) || !existsSync(dir)) throw error;
    }
    return dir;
  } finally {
    // Bazel makes tree artifacts read-only. Restore directory permissions only:
    // files can be hard links into the shared cache.
    execFileSync("find", [tmp, "-type", "d", "-exec", "chmod", "u+w", "{}", "+"]);
    rmSync(tmp, { recursive: true, force: true });
  }
}
