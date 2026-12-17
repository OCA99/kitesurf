// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Run node --test with Bazel's JUnit output file when one is requested.

import { spawnSync } from "node:child_process";
import { accessSync, constants } from "node:fs";
import { delimiter, join } from "node:path";

if (process.env.KITESURF_TEST_GIT) {
  const root = join(process.env.TEST_SRCDIR, process.env.KITESURF_TEST_GIT);
  const bin = join(root, "libexec/git-core");
  accessSync(join(bin, "git"), constants.X_OK);
  if (process.platform === "linux") process.env.LD_LIBRARY_PATH = join(root, "lib");
  process.env.GIT_EXEC_PATH = bin;
  process.env.GIT_TEMPLATE_DIR = join(root, "share/git-core/templates");
  process.env.GIT_CONFIG_NOSYSTEM = "1";
  process.env.GIT_CONFIG_GLOBAL = "/dev/null";
  process.env.PATH = bin + delimiter + process.env.PATH;
}

const reporters = ["--test-reporter=spec", "--test-reporter-destination=stdout"];
if (process.env.XML_OUTPUT_FILE) {
  reporters.push(
    "--test-reporter=junit",
    `--test-reporter-destination=${process.env.XML_OUTPUT_FILE}`,
  );
}
const result = spawnSync(process.execPath, ["--test", ...reporters, ...process.argv.slice(2)], {
  stdio: "inherit",
});
if (result.signal) console.error(`node --test died of ${result.signal}`);
process.exit(result.status ?? 1);
