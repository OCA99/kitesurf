// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Run one WPT bucket with its own wpt serve and Miniflare engine set.

import { spawn } from "node:child_process";
import {
  closeSync,
  existsSync,
  fstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import net from "node:net";
import os from "node:os";
import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { STOP_GRACE_MS, stopProcessGroup } from "./process-group.mjs";

import { stageWpt } from "./wpt-runtime.mjs";
import { isMain } from "./wpt-shared.mjs";

const ROOT = resolve(import.meta.dirname, "..");
const USAGE =
  "usage: node scripts/wpt-bucket.mjs --tests <json> --expectations <json> --dist <engine dist> --out-dir <dir> [--wpt-dir <dir>] [-j <engines>] [--draw]";
// Fixed non-ephemeral ports avoid wpt serve's undeduplicated get_port("") races on Linux.
export const WPT_SERVE_CONFIG = Object.freeze({
  ports: Object.freeze({
    http: [8000, 8001],
    "http-local": [8002],
    "http-public": [8003],
    https: [8443, 8444],
    "https-local": [8445],
    "https-public": [8446],
    h2: [9000],
    ws: [9001],
    wss: [9002],
    "webtransport-h3": [9003],
    "websocket-h3": [9004],
  }),
});
// Only the 11 servers wpt serve binds by default; H3 servers stay disabled.
export const WPT_PORTS = Object.freeze([
  ...WPT_SERVE_CONFIG.ports.http,
  ...WPT_SERVE_CONFIG.ports["http-local"],
  ...WPT_SERVE_CONFIG.ports["http-public"],
  ...WPT_SERVE_CONFIG.ports.https,
  ...WPT_SERVE_CONFIG.ports["https-local"],
  ...WPT_SERVE_CONFIG.ports["https-public"],
  ...WPT_SERVE_CONFIG.ports.h2,
  ...WPT_SERVE_CONFIG.ports.ws,
  ...WPT_SERVE_CONFIG.ports.wss,
]);
const EXIT_GRACE_MS = 30_000;
const PORT_RELEASE_MS = 15_000;
const LOG_TAIL_BYTES = 64 * 1024;

function parseArgs(argv) {
  const options = { engines: 2, port: 18787, attemptMs: 180_000, maxWallMs: 600_000 };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => argv[++i];
    if (arg === "--tests") options.tests = resolve(next());
    else if (arg === "--dist") options.dist = resolve(next());
    else if (arg === "--expectations") options.expectations = resolve(next());
    else if (arg === "--out-dir") options.outDir = resolve(next());
    else if (arg === "--wpt-dir") options.wptDir = resolve(next());
    else if (arg === "--hosts-file") options.hostsFile = resolve(next());
    else if (arg === "--revision-file")
      options.revision = JSON.parse(readFileSync(resolve(next()), "utf8")).revision;
    else if (arg === "-j") options.engines = parseInt(next(), 10);
    else if (arg === "--port") options.port = parseInt(next(), 10);
    else if (arg === "--attempt-ms") options.attemptMs = parseInt(next(), 10);
    else if (arg === "--max-wall-ms") options.maxWallMs = parseInt(next(), 10);
    else if (arg === "--draw") options.draw = true;
    else if (arg === "--help" || arg === "-h") {
      console.log(USAGE);
      process.exit(0);
    } else fail(`unknown option ${arg}\n${USAGE}`);
  }
  options.wptDir ??= resolve(process.env.KITESURF_WPT_DIR ?? resolve(ROOT, ".wpt"));
  options.hostsFile ??= process.env.KITESURF_WPT_HOSTS
    ? resolve(process.env.KITESURF_WPT_HOSTS)
    : undefined;
  if (!options.hostsFile && existsSync(resolve(options.wptDir, ".hosts")))
    options.hostsFile = resolve(options.wptDir, ".hosts");
  if (!options.tests || !options.expectations || !options.dist || !options.outDir) {
    fail(`--tests, --expectations, --dist, and --out-dir are required\n${USAGE}`);
  }
  return options;
}

let drawOut;
const children = new Set();

function track(child) {
  children.add(child);
  child.once("exit", () => children.delete(child));
  return child;
}

function stopChildren() {
  return Promise.all(Array.from(children, stopGroup));
}

function installSignalHandlers() {
  process.on("exit", () => void stopChildren());
  for (const [signal, code] of [
    ["SIGINT", 130],
    ["SIGTERM", 143],
    ["SIGHUP", 129],
  ]) {
    process.once(signal, async () => {
      await stopChildren();
      process.exit(code);
    });
  }
}

function printLogTail(log, maxLines = 40) {
  if (!log || !existsSync(log)) return;
  let fd;
  try {
    fd = openSync(log, "r");
    const size = fstatSync(fd).size;
    const length = Math.min(size, LOG_TAIL_BYTES);
    const buffer = Buffer.allocUnsafe(length);
    const bytesRead = readSync(fd, buffer, 0, length, size - length);
    console.error(buffer.toString("utf8", 0, bytesRead).split("\n").slice(-maxLines).join("\n"));
  } catch {
    // Ignore log read errors on teardown paths.
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

function fail(message, log) {
  console.error(`[wpt-bucket] ${message}`);
  printLogTail(log);
  if (drawOut) {
    mkdirSync(resolve(drawOut, "logs"), { recursive: true });
    writeFileSync(resolve(drawOut, "results.json"), JSON.stringify({ byFile: {} }) + "\n");
    writeFileSync(
      resolve(drawOut, "run.json"),
      JSON.stringify({ completed: false, error: message }) + "\n",
    );
    process.exit(0);
  }
  process.exit(2);
}

function gitHead(dir) {
  const head = readFileSync(resolve(dir, ".git/HEAD"), "utf8").trim();
  if (!head.startsWith("ref: ")) return head;
  const ref = resolve(dir, ".git", head.slice(5));
  return existsSync(ref) ? readFileSync(ref, "utf8").trim() : "";
}

function checkRevision(options) {
  if (!existsSync(resolve(options.wptDir, "wpt"))) fail(`no WPT checkout at ${options.wptDir}`);
  if (!options.revision) return;
  const marker = resolve(options.wptDir, ".revision");
  const head = resolve(options.wptDir, ".git/HEAD");
  const revision = existsSync(marker)
    ? readFileSync(marker, "utf8").trim()
    : existsSync(head)
      ? gitHead(options.wptDir)
      : "";
  if (revision !== options.revision)
    fail(
      `WPT corpus at ${options.wptDir} is ${revision || "unknown"}, expected ${options.revision}`,
    );
}

function childEnv(options) {
  const env = { ...process.env };
  if (!options.hostsFile) return env;
  const wrapper =
    process.env.NSS_WRAPPER_LIB ??
    ["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"]
      .map((dir) => resolve(dir, "libnss_wrapper.so"))
      .find((path) => existsSync(path));
  if (!wrapper) fail("a hosts file needs nss_wrapper; set NSS_WRAPPER_LIB");
  env.LD_PRELOAD = [wrapper, env.LD_PRELOAD].filter(Boolean).join(":");
  env.NSS_WRAPPER_HOSTS = options.hostsFile;
  env.RES_OPTIONS = "timeout:1 attempts:1";
  return env;
}

function probeTcp(port) {
  return new Promise((done) => {
    const socket = net.createConnection({ host: "127.0.0.1", port, timeout: 1000 });
    socket.once("connect", () => {
      socket.destroy();
      done(true);
    });
    socket.once("error", () => done(false));
    socket.once("timeout", () => {
      socket.destroy();
      done(false);
    });
  });
}

async function waitPortsFree(ports, label, stop = () => {}) {
  const deadline = Date.now() + PORT_RELEASE_MS;
  while ((await Promise.all(ports.map(probeTcp))).some(Boolean)) {
    if (Date.now() >= deadline) {
      await stop();
      fail(`ports ${ports.join("/")} remain occupied before ${label}`);
    }
    await sleep(250);
  }
}

function isProcessAlive(child) {
  return child.exitCode === null && child.signalCode === null;
}

// The batched runner's engines are process groups of their own, which only the runner stops; a
// SIGKILL to the runner leaves them running. The grace covers the runner's own engine stop.
function stopGroup(child) {
  if (!child?.pid || !isProcessAlive(child)) return;
  return stopProcessGroup(child.pid, 2 * STOP_GRACE_MS);
}

function terminateChild(child) {
  if (!child?.pid || !isProcessAlive(child)) return undefined;
  // Send SIGTERM first so wpt-batched tears down detached Miniflare engine groups.
  try {
    process.kill(child.pid, "SIGTERM");
  } catch {}
  return setTimeout(() => stopGroup(child), 10_000).unref();
}

function formatExit(child) {
  return child.signalCode ? `signal ${child.signalCode}` : `code ${child.exitCode}`;
}

/** @param {import("node:child_process").ChildProcess} serve
 * @param {(code: number | null, signal: string | null) => void} onExit
 * @returns {{ hasExited: () => boolean, detach: () => void }} */
export function watchServeExit(serve, onExit) {
  let exited = false;
  const trigger = (code, signal) => {
    if (exited) return;
    exited = true;
    onExit(code, signal);
  };
  if (!isProcessAlive(serve)) {
    trigger(serve.exitCode, serve.signalCode);
    return {
      hasExited: () => true,
      detach: () => {},
    };
  }
  serve.once("exit", trigger);
  return {
    hasExited: () => exited || !isProcessAlive(serve),
    detach: () => serve.off("exit", trigger),
  };
}

async function startWptServe(options, env, scratch) {
  await waitPortsFree(WPT_PORTS, "wpt serve");

  const configPath = resolve(scratch, "wpt-serve-config.json");
  writeFileSync(configPath, JSON.stringify(WPT_SERVE_CONFIG) + "\n");

  const log = resolve(options.outDir, "logs/wpt-serve.log");
  const fd = openSync(log, "w");
  const child = track(
    spawn(
      process.env.KITESURF_WPT_PYTHON ?? "python3",
      [
        "wpt",
        "--venv",
        resolve(scratch, "venv"),
        "--skip-venv-setup",
        "serve",
        "--config",
        configPath,
      ],
      {
        cwd: options.wptDir,
        env,
        stdio: ["ignore", fd, fd],
        detached: true,
      },
    ),
  );
  closeSync(fd);

  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    if (!isProcessAlive(child)) fail(`wpt serve exited with ${formatExit(child)}`, log);
    if ((await Promise.all(WPT_PORTS.map(probeTcp))).every(Boolean)) {
      if (!isProcessAlive(child)) fail(`wpt serve exited with ${formatExit(child)}`, log);
      return { child, log };
    }
    await sleep(250);
  }
  await stopGroup(child);
  fail(`wpt serve did not bind ports ${WPT_PORTS.join("/")} within 60 seconds`, log);
}

function runBatched(options, env, limitMs, serve, serveLog) {
  const args = [
    resolve(ROOT, "scripts/wpt-batched.mjs"),
    "--tests-file",
    options.tests,
    "--expectations",
    options.expectations,
    "-j",
    String(options.engines),
    "--port",
    String(options.port),
    "--no-build",
    "--no-record",
    "--no-report",
    "--engine-launcher",
    "miniflare",
    "--engine-dist",
    options.dist,
    ...(options.draw ? [] : ["--skip-expected-timeouts", "--skip-expected-crashes"]),
    "--engine-log-dir",
    resolve(options.outDir, "logs"),
    "--results-out",
    resolve(options.outDir, "results.json"),
    "--full-out",
    resolve(options.outDir, "full.json"),
  ];
  return new Promise((done) => {
    if (!isProcessAlive(serve)) {
      console.error(
        `[wpt-bucket] wpt serve exited before bucket started (${formatExit(serve)}); aborting`,
      );
      printLogTail(serveLog);
      done(bucketOutcome({ code: 2, signal: null, finished: false, serveFailed: true }));
      return;
    }

    const child = track(
      spawn(process.execPath, args, {
        cwd: ROOT,
        env,
        stdio: ["ignore", "inherit", "inherit"],
        detached: true,
      }),
    );

    let finished = false;
    let grace;
    let killFallback;
    const serveGuard = watchServeExit(serve, (code, signal) => {
      const reason = signal ? `signal ${signal}` : `code ${code}`;
      console.error(`[wpt-bucket] wpt serve exited during bucket (${reason}); stopping the bucket`);
      printLogTail(serveLog);
      killFallback ??= terminateChild(child);
    });
    const watchdog = setTimeout(() => {
      console.error(`[wpt-bucket] watchdog: no result after ${limitMs} ms; stopping the bucket`);
      killFallback ??= terminateChild(child);
    }, limitMs);
    const poll = setInterval(() => {
      if (!existsSync(resolve(options.outDir, "full.json"))) return;
      clearInterval(poll);
      grace = setTimeout(() => {
        finished = true;
        stopGroup(child);
      }, EXIT_GRACE_MS).unref();
    }, 500);

    child.on("exit", (code, signal) => {
      serveGuard.detach();
      clearTimeout(watchdog);
      clearTimeout(grace);
      clearTimeout(killFallback);
      clearInterval(poll);
      done(bucketOutcome({ code, signal, finished, serveFailed: serveGuard.hasExited() }));
    });
  });
}

/** @param {{ code: number | null, signal: string | null, finished: boolean,
 * serveFailed: boolean }} args
 * @returns {{ code: number, finished: boolean, serveFailed: boolean }} */
export function bucketOutcome({ code, signal, finished, serveFailed }) {
  return {
    code: serveFailed || signal ? 2 : (code ?? 2),
    finished: !serveFailed && finished,
    serveFailed,
  };
}

/** @param {{ listed: string[], received: Record<string, unknown>, code: number | null,
 * finished: boolean, serveFailed?: boolean }} args @returns {boolean} */
export function isBucketComplete({ listed, received, code, finished, serveFailed = false }) {
  if (serveFailed) return false;
  const missing = listed.filter((test) => !Object.hasOwn(received, test));
  return (code === 0 || code === 1 || finished) && missing.length === 0;
}

function readReceivedResults(resultPath) {
  if (!existsSync(resultPath)) return {};
  try {
    const parsed = JSON.parse(readFileSync(resultPath, "utf8"));
    if (parsed && typeof parsed.byFile === "object" && parsed.byFile !== null) {
      return parsed.byFile;
    }
  } catch (error) {
    console.error(`[wpt-bucket] could not parse ${resultPath}: ${error.message}`);
  }
  return {};
}

/** @param {{ tests: string, outDir: string }} options
 * @param {{ code: number, finished: boolean, serveFailed?: boolean }} result
 * @returns {boolean} */
export function isAttemptComplete(options, result) {
  if (result.serveFailed) return false;
  const listed = JSON.parse(readFileSync(options.tests, "utf8"));
  const received = readReceivedResults(resolve(options.outDir, "results.json"));
  const missing = listed.filter((test) => !Object.hasOwn(received, test));
  if (missing.length)
    console.error(
      `[wpt-bucket] ${missing.length} of ${listed.length} tests have no result, e.g. ${missing[0]}`,
    );
  return isBucketComplete({
    listed,
    received,
    code: result.code,
    finished: result.finished,
    serveFailed: false,
  });
}

async function attempt(options, env, scratch, limitMs) {
  for (const file of ["results.json", "full.json"])
    rmSync(resolve(options.outDir, file), { force: true });
  const { child: serve, log: serveLog } = await startWptServe(options, env, scratch);
  try {
    const ports = Array.from({ length: 2 * options.engines }, (_, index) => options.port + index);
    await waitPortsFree(ports, "engines", () => stopGroup(serve));
    const result = await runBatched(options, env, limitMs, serve, serveLog);
    return { code: result.code, completed: isAttemptComplete(options, result) };
  } finally {
    await stopGroup(serve);
  }
}

async function main(argv) {
  installSignalHandlers();
  stageWpt({ serve: true });
  const options = parseArgs(argv);
  if (options.draw) drawOut = options.outDir;
  checkRevision(options);
  mkdirSync(resolve(options.outDir, "logs"), { recursive: true });
  const scratch = mkdtempSync(resolve(os.tmpdir(), "wpt-bucket-"));
  const env = childEnv(options);
  const started = Date.now();
  let result;
  try {
    result = await attempt(options, env, scratch, Math.min(options.attemptMs, options.maxWallMs));
    const remaining = options.maxWallMs - (Date.now() - started);
    if (!result.completed && remaining >= 60_000) {
      console.error(
        `[wpt-bucket] attempt one incomplete after ${Date.now() - started} ms; retrying once`,
      );
      const logs = resolve(options.outDir, "logs");
      const previous = resolve(options.outDir, "attempt-1-logs");
      renameSync(logs, previous);
      mkdirSync(logs, { recursive: true });
      renameSync(previous, resolve(logs, "attempt-1"));
      result = { ...(await attempt(options, env, scratch, remaining)), retried: true };
    }
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
  const summary = {
    exit: result.code,
    completed: result.completed,
    retried: !!result.retried,
    wallMs: Date.now() - started,
  };
  writeFileSync(resolve(options.outDir, "run.json"), JSON.stringify(summary) + "\n");
  console.log(
    `[wpt-bucket] ${summary.completed ? "completed" : "failed"}: batched exit ${result.code} in ${summary.wallMs} ms${summary.retried ? " (retried)" : ""}`,
  );
  if (options.draw && !summary.completed)
    writeFileSync(resolve(options.outDir, "results.json"), JSON.stringify({ byFile: {} }) + "\n");
  process.exit(summary.completed || options.draw ? 0 : 2);
}

if (isMain(import.meta.url)) await main(process.argv.slice(2));
