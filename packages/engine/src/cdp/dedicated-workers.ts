// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Tracks page-created dedicated workers and routes their events into CDP sessions.

import type {
  WorkerEventParams,
  WorkerImportedScript,
  WorkerNavigatorInfo,
  WorkerUpstreamMessage,
} from "@kitesurf/jsrpc-types/dedicated-worker";
import type { ReceivedUpstreamParams, UpstreamEventName } from "@kitesurf/jsrpc-types/page-script";
import type { DispatchCtx } from "./dispatch.ts";
import type { TargetState } from "./types.ts";
import type { PageScriptStub } from "../eval/page-script.ts";
import type { DynamicWorkerBudget, WorkerLease } from "../eval/worker-budget.ts";
import type { DedicatedWorkerHandle } from "../eval/dedicated-worker.ts";
import { originOf, pageIsolateCaps } from "../eval/page-script.ts";
import {
  registerIsolateLimitListener,
  unregisterIsolateLimitListener,
} from "../eval/limit-registry.ts";
import { cookieKeyFor } from "./cookie-jar-registry.ts";
import { effectiveExtraHeaders, liveExtraHeadersTarget } from "./network.ts";

const WORKER_TARGET_ID_LABEL_CHARS = 8;
const MAX_WORKER_URL_PREVIEW_CHARS = 80;
export const MAX_PENDING_WORKER_MESSAGES = 256;
// One worker that already holds an isolate slot may buffer past the per-worker
// cap because it drains on the next turn, so the connection-wide cap has to sit
// above a single worker's allowance and only bound the case of many queued
// workers buffering at once.
export const MAX_TOTAL_PENDING_WORKER_MESSAGES = MAX_PENDING_WORKER_MESSAGES * 4;
// A worker that holds an isolate slot drains on its next turn, so it keeps a larger allowance
// than a queued worker. The spawn window is still bounded: a page can flush its whole message
// queue before the worker reports started.
export const MAX_LEASED_PENDING_WORKER_MESSAGES = MAX_TOTAL_PENDING_WORKER_MESSAGES * 4;

export interface WorkerOwner {
  target: TargetState;
  frameId: string;
  documentKey: string;
  url: string;
  origin: string;
  loaderId: string;
  stub: PageScriptStub;
  targetEpoch: number;
  frameEpoch: number;
}

interface WorkerEntry {
  key: string;
  connectionId: string;
  label: string;
  workerId: number;
  owner: WorkerOwner;
  lease: WorkerLease | null;
  cancelWait: (() => void) | null;
  handle: DedicatedWorkerHandle | null;
  started: boolean;
  pending: unknown[];
  // How many of `pending` the connection-wide cap counted; only unleased messages do.
  countedPending: number;
  dead: boolean;
  wallTimer: ReturnType<typeof setTimeout> | null;
}

/** What a worker needs once the budget grants it a lease. */
interface WorkerStart {
  url: string;
  source: string;
  importBase: string;
  imports: WorkerImportedScript[];
  name: string;
  origin: string;
  baseUrl: string;
  navigator: unknown;
  lease: WorkerLease;
}

let nextDocumentSerial = 1;

export function isWorkerUpstreamEvent(event: UpstreamEventName): boolean {
  return (
    event === "kitesurf.workerCreate" ||
    event === "kitesurf.workerPostMessage" ||
    event === "kitesurf.workerTerminate"
  );
}

function workerLabel(owner: WorkerOwner, workerId: number): string {
  const targetPrefix = owner.target.targetId.slice(0, WORKER_TARGET_ID_LABEL_CHARS);
  return `worker-${targetPrefix}-${owner.documentKey}-${workerId}`;
}

function protocolOf(url: string): string {
  try {
    return new URL(url).protocol;
  } catch {
    return "";
  }
}

function readImports(raw: unknown): WorkerImportedScript[] {
  if (!Array.isArray(raw)) return [];
  const imports: WorkerImportedScript[] = [];
  for (const item of raw) {
    if (typeof item !== "object" || item === null) continue;
    const url: unknown = Reflect.get(item, "url");
    const source: unknown = Reflect.get(item, "source");
    const muted = Reflect.get(item, "muted") === true;
    if (typeof url === "string" && typeof source === "string") imports.push({ url, source, muted });
  }
  return imports;
}

function readNavigator(raw: unknown): WorkerNavigatorInfo {
  const field = (key: string): unknown =>
    typeof raw === "object" && raw !== null ? Reflect.get(raw, key) : undefined;
  const str = (v: unknown, fallback = "") => (typeof v === "string" ? v : fallback);
  const languages = field("languages");
  return {
    userAgent: str(field("userAgent")),
    language: str(field("language"), "en-US"),
    languages: Array.isArray(languages)
      ? languages.filter((l): l is string => typeof l === "string")
      : ["en-US"],
    platform: str(field("platform")),
  };
}

export class DedicatedWorkers {
  private workers = new Map<string, WorkerEntry>();
  private targetEpochs = new Map<string, number>();
  private frameEpochs = new Map<string, number>();
  // Buffered messages across every unstarted worker on this connection.
  private totalPendingMessages = 0;

  constructor(
    private readonly budget: DynamicWorkerBudget,
    private readonly waitUntil: (promise: Promise<unknown>) => void,
  ) {}

  get live(): number {
    return this.workers.size;
  }

  ownerFor(
    target: TargetState,
    frameId: string,
    stub: PageScriptStub,
    url: string,
    loaderId: string,
    origin: string,
  ): WorkerOwner {
    return {
      target,
      frameId,
      documentKey: String(nextDocumentSerial++),
      url,
      origin,
      loaderId,
      stub,
      targetEpoch: this.targetEpochs.get(target.targetId) ?? 0,
      frameEpoch: this.frameEpochs.get(`${target.targetId}|${frameId}`) ?? 0,
    };
  }

  handle(
    ctx: DispatchCtx,
    owner: WorkerOwner,
    event: UpstreamEventName,
    params: ReceivedUpstreamParams,
  ): void {
    if (ctx.browser.wsClosing) return;
    const workerId = typeof params.workerId === "number" ? params.workerId : -1;
    if (workerId <= 0) return;
    const key = `${owner.target.targetId}|${owner.frameId}|${owner.documentKey}|${workerId}`;
    if (event === "kitesurf.workerCreate") {
      this.create(ctx, owner, key, workerId, params);
      return;
    }
    const entry = this.workers.get(key);
    if (!entry || entry.dead) return;
    if (event === "kitesurf.workerTerminate") {
      this.retire(entry, "Worker.terminate()");
      return;
    }
    if (event === "kitesurf.workerPostMessage") {
      if (!entry.started) {
        // Only a worker still waiting for a slot counts against the caps. One that holds a lease
        // drains on its next turn, so it keeps its unbounded allowance until it starts.
        if (entry.lease === null) {
          if (
            entry.pending.length >= MAX_PENDING_WORKER_MESSAGES ||
            this.totalPendingMessages >= MAX_TOTAL_PENDING_WORKER_MESSAGES
          ) {
            this.kill(entry, "", "Worker message queue limit exceeded before startup");
            return;
          }
          this.totalPendingMessages += 1;
          entry.countedPending += 1;
        } else if (entry.pending.length >= MAX_LEASED_PENDING_WORKER_MESSAGES) {
          this.kill(entry, "", "Worker message queue limit exceeded before startup");
          return;
        }
        entry.pending.push(params.data);
        return;
      }
      this.deliver(entry, params.data);
    }
  }

  terminateTarget(targetId: string, reason: string): void {
    this.targetEpochs.set(targetId, (this.targetEpochs.get(targetId) ?? 0) + 1);
    for (const entry of [...this.workers.values()]) {
      if (entry.owner.target.targetId === targetId) this.retire(entry, reason);
    }
  }

  terminateFrame(targetId: string, frameId: string, reason: string): void {
    const frameKey = `${targetId}|${frameId}`;
    this.frameEpochs.set(frameKey, (this.frameEpochs.get(frameKey) ?? 0) + 1);
    for (const entry of [...this.workers.values()]) {
      if (entry.owner.target.targetId === targetId && entry.owner.frameId === frameId) {
        this.retire(entry, reason);
      }
    }
  }

  terminateAll(reason: string): void {
    for (const entry of [...this.workers.values()]) this.retire(entry, reason);
  }

  private ownerAlive(ctx: DispatchCtx, owner: WorkerOwner): boolean {
    const targetId = owner.target.targetId;
    return (
      ctx.browser.targets.get(targetId) === owner.target &&
      (this.targetEpochs.get(targetId) ?? 0) === owner.targetEpoch &&
      (this.frameEpochs.get(`${targetId}|${owner.frameId}`) ?? 0) === owner.frameEpoch
    );
  }

  private create(
    ctx: DispatchCtx,
    owner: WorkerOwner,
    key: string,
    workerId: number,
    params: ReceivedUpstreamParams,
  ): void {
    if (this.workers.has(key)) return;
    const url = typeof params.url === "string" ? params.url : "";
    if (!this.ownerAlive(ctx, owner)) {
      this.fail(owner, workerId, url, "the creating document is gone");
      return;
    }
    const source = typeof params.source === "string" ? params.source : "";
    const imports = readImports(params.imports);
    const importBase = typeof params.importBase === "string" ? params.importBase : "";
    const name = typeof params.name === "string" ? params.name : "";
    const protocol = protocolOf(url);
    let origin: string;
    let baseUrl: string;
    if (protocol === "http:" || protocol === "https:") {
      if (!owner.origin || originOf(url) !== owner.origin) {
        this.fail(owner, workerId, url, "worker script is not same-origin with its creator");
        return;
      }
      origin = owner.origin;
      baseUrl = url;
    } else if (protocol === "blob:") {
      origin = owner.origin;
      baseUrl = owner.url;
    } else if (protocol === "data:") {
      origin = "";
      baseUrl = "";
    } else {
      this.fail(owner, workerId, url, "unsupported worker URL scheme");
      return;
    }
    const label = workerLabel(owner, workerId);
    const entry: WorkerEntry = {
      key,
      connectionId: ctx.connectionId,
      label,
      workerId,
      owner,
      lease: null,
      cancelWait: null,
      handle: null,
      started: false,
      pending: [],
      countedPending: 0,
      dead: false,
      wallTimer: null,
    };
    this.workers.set(key, entry);
    const admission = this.budget.admitWorker(
      (lease) => {
        entry.cancelWait = null;
        if (entry.dead || !this.ownerAlive(ctx, owner)) {
          lease.release();
          if (!entry.dead)
            this.kill(entry, url, "Failed to start worker: the creating document is gone", true);
          return;
        }
        entry.lease = lease;
        this.startWorker(ctx, entry, {
          url,
          source,
          importBase,
          imports,
          name,
          origin,
          baseUrl,
          navigator: params.navigator,
          lease,
        });
      },
      () => {
        entry.cancelWait = null;
        if (entry.dead) return;
        this.kill(entry, url, "Failed to start worker: no isolate slot is free for this worker");
      },
    );
    if (admission.status === "queued") {
      entry.cancelWait = admission.cancel;
    } else if (admission.status === "full") {
      this.workers.delete(key);
      entry.dead = true;
      console.warn(
        `[kitesurf-worker] connection ${ctx.connectionId}: budget full, ` +
          `new Worker(${url.slice(0, MAX_WORKER_URL_PREVIEW_CHARS)}) fails ` +
          `(${this.budget.describe()})`,
      );
      this.fail(owner, workerId, url, "no isolate slot is free for this worker");
    }
  }

  /** Starts a worker that holds a lease, whether granted now or queued. */
  private startWorker(ctx: DispatchCtx, entry: WorkerEntry, start: WorkerStart): void {
    const {
      url,
      source,
      importBase,
      imports,
      name,
      origin,
      baseUrl,
      navigator: navigatorInfo,
    } = start;
    const { owner, workerId, label } = entry;
    const target = owner.target;
    const caps = pageIsolateCaps(ctx.env, ctx.browser.isolateCapOverrides);
    if (caps.wallMs > 0) {
      entry.wallTimer = setTimeout(() => {
        entry.wallTimer = null;
        this.kill(
          entry,
          url,
          `Kitesurf: worker exceeded its wall-clock time limit (${caps.wallMs} ms) and was terminated.`,
        );
      }, caps.wallMs);
    }
    registerIsolateLimitListener(label, (notice) => {
      if (entry.dead) return;
      const what =
        notice.kind === "cpu"
          ? "CPU time limit"
          : notice.kind === "memory"
            ? "memory limit"
            : notice.kind === "wall"
              ? "wall-clock time limit"
              : "isolate (reclaimed by the platform)";
      const gone = notice.kind !== "wall";
      this.kill(entry, url, `Kitesurf: worker exceeded its ${what} and was terminated.`, gone);
    });
    const cookieKey = cookieKeyFor(ctx.connectionId, target.browserContextId);
    const navigator = readNavigator(navigatorInfo);
    const timeOrigin = Date.now();
    void (async () => {
      try {
        const { spawnDedicatedWorker } = await import("../eval/dedicated-worker.ts");
        if (entry.dead) return;
        entry.handle = spawnDedicatedWorker(ctx.env, ctx.ctx, {
          connectionId: ctx.connectionId,
          cookieKey,
          label,
          origin,
          creatorUrl: owner.url,
          frameId: owner.frameId,
          loaderId: owner.loaderId,
          extraHeaders: effectiveExtraHeaders(target),
          extraHeadersTargetId: liveExtraHeadersTarget(ctx.connectionId, target),
          cpuMs: caps.cpuMs,
          source,
          imports,
          sandboxOutbound: ctx.browser.sandboxOutbound,
          onUpstream: (message) => this.fromWorker(entry, message),
        });
        const reply = await entry.handle.start({
          url,
          baseUrl,
          origin,
          name,
          navigator,
          connectionId: ctx.connectionId,
          frameId: owner.frameId,
          cookieKey,
          timeOrigin,
          importBase,
          imports: imports.map(({ url: importUrl, muted }) => ({ url: importUrl, muted })),
        });
        if (entry.dead) return;
        if (reply.parseError) {
          this.toPage(entry, { workerId, type: "loadError" });
          this.retire(entry, "worker script failed to parse");
          return;
        }
        entry.started = true;
        if (reply.error) {
          this.toPage(entry, { workerId, type: "error", ...reply.error });
        }
        const pending = entry.pending;
        entry.pending = [];
        this.totalPendingMessages -= entry.countedPending;
        entry.countedPending = 0;
        for (const data of pending) this.deliver(entry, data);
      } catch (err) {
        if (entry.dead) return;
        const detail = err instanceof Error ? err.message : String(err);
        console.warn(
          `[kitesurf-worker] ${label} (connection ${ctx.connectionId}): ` +
            `spawn failed for ${url.slice(0, MAX_WORKER_URL_PREVIEW_CHARS)}:`,
          err instanceof Error ? (err.stack ?? detail) : detail,
        );
        this.kill(entry, url, `Failed to start worker: ${detail}`);
      }
    })();
  }

  private deliver(entry: WorkerEntry, data: unknown): void {
    void entry.handle?.deliverMessage(data).catch((err) => {
      if (entry.dead) return;
      const detail = err instanceof Error ? err.message : String(err);
      this.kill(entry, "", `Kitesurf: the worker stopped unexpectedly (${detail}).`);
    });
  }

  private fromWorker(entry: WorkerEntry, message: WorkerUpstreamMessage): void {
    if (entry.dead) return;
    const workerId = entry.workerId;
    if (message.event === "worker.message") {
      this.toPage(entry, { workerId, type: "message", data: message.params.data });
    } else if (message.event === "worker.error") {
      const params = message.params;
      this.toPage(entry, {
        workerId,
        type: "error",
        message: String(params.message ?? ""),
        filename: String(params.filename ?? ""),
        lineno: Number(params.lineno ?? 0) | 0,
        colno: Number(params.colno ?? 0) | 0,
      });
    } else if (message.event === "worker.closed") {
      this.toPage(entry, { workerId, type: "closed" });
      this.retire(entry, "self.close()");
    }
  }

  private toPage(entry: WorkerEntry, params: WorkerEventParams): void {
    void entry.owner.stub.deliverWorkerEvent(params).catch((err: unknown) => {
      console.debug(
        `[kitesurf-worker] ${entry.label} (connection ${entry.connectionId}): ` +
          `dropped a ${params.type} event for a gone document:`,
        err instanceof Error ? err.message : String(err),
      );
    });
  }

  private kill(entry: WorkerEntry, filename: string, message: string, gone = false): void {
    const workerId = entry.workerId;
    this.toPage(entry, { workerId, type: "error", message, filename, lineno: 0, colno: 0 });
    this.toPage(entry, { workerId, type: "closed" });
    this.retire(entry, message, gone);
  }

  private fail(owner: WorkerOwner, workerId: number, url: string, reason: string): void {
    const stub = owner.stub;
    const label = workerLabel(owner, workerId);
    void stub
      .deliverWorkerEvent({
        workerId,
        type: "error",
        message: `Failed to start worker: ${reason}`,
        filename: url,
        lineno: 0,
        colno: 0,
      })
      .then(() => stub.deliverWorkerEvent({ workerId, type: "closed" }))
      .catch((err: unknown) => {
        console.debug(
          `[kitesurf-worker] ${label}: could not report "${reason}" to a gone document:`,
          err instanceof Error ? err.message : String(err),
        );
      });
  }

  private retire(entry: WorkerEntry, reason: string, gone = false): void {
    if (entry.dead) return;
    entry.dead = true;
    this.totalPendingMessages -= entry.countedPending;
    entry.countedPending = 0;
    entry.pending = [];
    entry.cancelWait?.();
    entry.cancelWait = null;
    if (entry.wallTimer) clearTimeout(entry.wallTimer);
    entry.wallTimer = null;
    unregisterIsolateLimitListener(entry.label);
    this.workers.delete(entry.key);
    entry.lease?.release();
    const handle = entry.handle;
    if (!handle) return;
    this.waitUntil(handle.terminate(reason, { gone }).then(() => this.budget.noteIsolateKilled()));
  }
}
