// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, rmSync, statfsSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

function workspace() {
  const scratch = process.env.KITESURF_WPT_SCRATCH;
  if (scratch) {
    try {
      // One corpus needs about 1 GiB and 176k inodes. Some Linux runtimes
      // mount a much smaller shared memory volume or none at all.
      const { bavail, bsize, ffree } = statfsSync(scratch);
      if (bavail * bsize >= 2 ** 31 && ffree >= 200_000)
        return mkdtempSync(join(scratch, "wpt-src-"));
    } catch {
      // This is only a staging optimization. Keep the usual temporary
      // directory when the mount is missing or read-only.
    }
  }
  return mkdtempSync(join(tmpdir(), "wpt-src-"));
}

/** WPT writes into the tree, so retries cannot share a checkout.
 * @param {{serve: boolean}} options @returns {void} */
export function stageWpt({ serve }) {
  if (!process.env.KITESURF_WPT_RUNTIME) return;
  const runtime = resolve(process.env.KITESURF_WPT_RUNTIME);
  const cwd = workspace();
  process.once("exit", () => rmSync(cwd, { recursive: true, force: true }));
  const started = Date.now();
  execFileSync(
    join(runtime, "bin/bsdtar"),
    ["-xf", join(runtime, "wpt.tar.gz"), "--strip-components=1"],
    { cwd },
  );
  copyFileSync(join(runtime, ".revision"), join(cwd, ".revision"));
  process.env.KITESURF_WPT_DIR = cwd;
  process.env.KITESURF_WPT_PYTHON = join(runtime, "bin/python3");
  process.env.PYTHONNOUSERSITE = "1";
  process.env.PYTHONDONTWRITEBYTECODE = "1";
  if (serve && process.platform === "linux") {
    const hosts = execFileSync(
      process.env.KITESURF_WPT_PYTHON,
      ["wpt", "--venv", join(cwd, ".venv"), "--skip-venv-setup", "make-hosts-file"],
      { cwd, encoding: "utf8" },
    );
    const entries = hosts.split("\n").filter((line) => /^[0-9a-fA-F:.]+\s/.test(line));
    if (entries.length < 50) throw new Error("WPT generated an incomplete host list");
    writeFileSync(join(cwd, ".hosts"), entries.join("\n") + "\n");
    process.env.NSS_WRAPPER_LIB = join(runtime, "libnss_wrapper.so");
  }
  console.log(`[wpt] staged pinned corpus in ${Date.now() - started}ms`);
}
