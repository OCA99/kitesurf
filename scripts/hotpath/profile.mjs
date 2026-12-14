// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { spawn } from "node:child_process";
import { once } from "node:events";
import { resolve } from "node:path";
import { startEngine } from "../../packages/engine-server/server.mjs";

const [profiler, ...args] = process.argv.slice(2);
let requestedKills = 0;
let terminations = 0;
let runtimeError = false;
const { miniflare, url } = await startEngine({
  dist: resolve(import.meta.dirname, "../../packages/engine/dist"),
  port: 0,
  handleStructuredLogs({ level, message }) {
    // workerd reports a native error for each isolate the engine retires on navigation.
    // Its stderr and the engine's kill markers on stdout can arrive in either order.
    if (message.startsWith("[ks-kill] ")) requestedKills++;
    if (level === "error" && message.includes("failed: script terminated for unknown reasons")) {
      terminations++;
      return;
    }
    if (level === "error") runtimeError = true;
    if (level === "error" || level === "warn") console.error(message);
  },
});
try {
  const child = spawn(resolve(profiler), [url.port, ...args], { stdio: "inherit" });
  const [code] = await once(child, "exit");
  process.exitCode = code ?? 1;
} finally {
  await miniflare.dispose();
}
if (terminations > requestedKills) throw new Error("Unexpected workerd isolate termination");
if (runtimeError) process.exitCode = 1;
