// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

/** Specs write into the npm tree, so each action needs a private copy.
 * @returns {string | null} The writable workspace, or null outside Bazel. */
export function unpackWorkspace() {
  const archive = process.env.KITESURF_BROWSER_WORKSPACE;
  if (!archive) return null;
  const cwd = mkdtempSync(join(tmpdir(), "browser-"));
  process.once("exit", () => rmSync(cwd, { recursive: true, force: true }));
  execFileSync(resolve(process.env.KITESURF_ARCHIVE_TAR), ["-xf", resolve(archive)], { cwd });
  return cwd;
}
