// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, renameSync, rmSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

function git(root, ...args) {
  return execFileSync("git", args, { cwd: root, encoding: "utf8" }).trim();
}

/** @param {string} root
 * @returns {{commit: string, dirty: boolean}} */
export function candidateRevision(root) {
  return {
    commit: git(root, "rev-parse", "HEAD"),
    dirty: git(root, "status", "--porcelain").length !== 0,
  };
}

/** @param {string} root @param {string} ref
 * @returns {{commit: string, dir: string}} */
export function buildBaseline(root, ref) {
  const commit = git(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}");
  const cache = join(homedir(), ".cache", "kitesurf", "bench-core");
  const dir = join(cache, commit);
  if (existsSync(dir)) return { commit, dir };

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
    execFileSync(
      "bazel",
      [
        "--batch",
        "--output_base=" + join(tmp, "output"),
        "build",
        "--jobs=3",
        "--lockfile_mode=error",
        "--disk_cache=" + join(cache, "actions"),
        "//packages/core/pkg:pkg",
      ],
      { cwd, stdio: ["ignore", 2, 2] },
    );
    const built = join(tmp, "artifacts");
    mkdirSync(built);
    for (const file of ["kitesurf_core.glue.js", "kitesurf_core_bg.wasm"]) {
      copyFileSync(join(cwd, "bazel-bin/packages/core/pkg", file), join(built, file));
    }
    renameSync(built, dir);
    return { commit, dir };
  } finally {
    // Bazel makes tree artifacts read-only. Restore directory permissions only:
    // files can be hard links into the shared cache.
    execFileSync("find", [tmp, "-type", "d", "-exec", "chmod", "u+w", "{}", "+"]);
    rmSync(tmp, { recursive: true, force: true });
  }
}
