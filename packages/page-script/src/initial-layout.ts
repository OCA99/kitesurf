// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

export interface InitialLayoutDclGate {
  hasPendingCriticalResources(): boolean;
  blockingInflightCount(): number;
  drainSettleMicrotasks(): Promise<void>;
  resolveInitialLayoutOnce(): boolean;
}

/**
 * Resolves initial layout at DCL when no critical stylesheet is pending, after flushing parser
 * subresource microtasks so FetchSlots opens outbound image sockets before synchronous layout.
 * Returns null on the synchronous fast path.
 */
export function resolveInitialLayoutAtDcl(gate: InitialLayoutDclGate): Promise<void> | null {
  if (gate.hasPendingCriticalResources()) return null;
  if (gate.blockingInflightCount() === 0) {
    if (!gate.hasPendingCriticalResources()) gate.resolveInitialLayoutOnce();
    return null;
  }
  return gate.drainSettleMicrotasks().then(() => {
    if (!gate.hasPendingCriticalResources()) gate.resolveInitialLayoutOnce();
  });
}
