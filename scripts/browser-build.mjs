// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const [suite, source, manifest, npm, tar, git, output, shell] = process.argv.slice(2);
const scratch = mkdtempSync(join(tmpdir(), suite + "-"));
const cwd = join(scratch, "workspace");
const bin = join(scratch, "bin");
const npmCli = join(scratch, "package/bin/npm-cli.js");
const node = process.env.JS_BINARY__NODE_BINARY ?? process.execPath;
const env = {
  HOME: scratch,
  LD_LIBRARY_PATH: resolve(git, "lib"),
  PATH: bin,
  TMPDIR: scratch,
  npm_config_cache: join(scratch, "cache"),
  npm_config_offline: "true",
  npm_config_ignore_scripts: "true",
  npm_config_fund: "false",
  npm_config_audit: "false",
  npm_config_update_notifier: "false",
  PUPPETEER_SKIP_DOWNLOAD: "1",
  PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD: "1",
  ELECTRON_SKIP_BINARY_DOWNLOAD: "1",
  WIREIT_CACHE: "none",
};

function run(file, args) {
  execFileSync(file, args, { cwd, env, stdio: "inherit" });
}

function install() {
  mkdirSync(bin);
  mkdirSync(cwd);
  symlinkSync(node, join(bin, "node"));
  symlinkSync(npmCli, join(bin, "npm"));
  symlinkSync(resolve(shell), join(bin, "sh"));
  run(resolve(tar), ["-xf", resolve(npm), "-C", scratch]);
  run(resolve(tar), ["-xf", resolve(source), "--strip-components=1"]);

  // Even the nested npm ci in Playwright's build must use only declared tarballs.
  // Keep the lock's integrity fields so npm checks the bytes a second time.
  for (const [file, entries] of Object.entries(JSON.parse(readFileSync(manifest, "utf8")))) {
    const path = join(cwd, file);
    const lock = JSON.parse(readFileSync(path, "utf8"));
    for (const [name, archive] of Object.entries(entries)) {
      lock.packages[name].resolved = "file:" + resolve(dirname(manifest), archive);
    }
    writeFileSync(path, JSON.stringify(lock));
  }
  run(node, [npmCli, "ci"]);
}

function build() {
  const patches = join(import.meta.dirname, "patches", suite);
  for (const patch of readdirSync(patches)
    .filter((file) => file.endsWith(".patch"))
    .sort()) {
    run(resolve(git, "libexec/git-core/git"), [
      "apply",
      "--whitespace=nowarn",
      join(patches, patch),
    ]);
  }
  if (suite === "puppeteer") {
    for (const name of ["@puppeteer/eslint", "@puppeteer-test/test", "@puppeteer/mocha-runner"]) {
      run(node, [npmCli, "run", "build", "--workspace", name]);
    }
  } else {
    run(node, [npmCli, "run", "build"]);
  }
}

try {
  install();
  build();
  const { create } = createRequire(npmCli)("tar");
  // The build report embeds the scratch path. Neither it nor the compilers and
  // linters should travel with every spec, even when the workspace build is cached.
  const excluded = new Set([
    ".github",
    ".azure-pipelines",
    "docs",
    "examples",
    "website",
    "browser_patches",
    "packages/playwright-client/lib/index.mjs.txt",
    "packages/ng-schematics",
    "tools/docgen",
    "tools/eslint",
    "node_modules/@duckdb",
    "node_modules/@rolldown",
    "node_modules/@esbuild",
    "node_modules/tsd",
    "node_modules/eslint",
    "node_modules/eslint-plugin-import",
    "node_modules/eslint-plugin-tsdoc",
    "node_modules/typescript",
    "node_modules/.bin",
    "tests/playwright-test",
  ]);
  const filter = (file) =>
    !excluded.has(file) &&
    !file.endsWith("package-lock.json") &&
    !file.endsWith(".tsbuildinfo") &&
    !file.endsWith(".wireit");
  await create(
    { file: resolve(output), cwd, filter, portable: true, noMtime: true, gzip: { level: 1 } },
    readdirSync(cwd)
      .filter((name) => !excluded.has(name))
      .sort(),
  );
} finally {
  rmSync(scratch, { recursive: true, force: true });
}
