// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Encodes a string to UTF-8 a bounded chunk at a time, for streaming it into wasm.

const encoder = new TextEncoder();

const isHighSurrogate = (unit: number) => unit >= 0xd800 && unit <= 0xdbff;

// Shared scratch buffer for non-reentrant calls so repeated scans avoid 96 KiB allocations.
let scratchBuffer: Uint8Array | null = null;
let scratchInUse = false;

/**
 * Calls `onChunk` with `text` as UTF-8, `chunkUnits` at a time, in one reused buffer that is valid
 * only during the call; the chunks join to `TextEncoder.encode(text)` and never split a character.
 */
export function forEachUtf8Chunk(
  text: string,
  chunkUnits: number,
  onChunk: (bytes: Uint8Array) => void,
): void {
  if (text.length === 0) return;
  const units = Math.max(2, Math.floor(chunkUnits));
  // Each UTF-16 unit encodes to at most three bytes.
  const needed = units * 3;
  const borrowed = !scratchInUse;
  let buffer: Uint8Array;
  if (borrowed) {
    if (!scratchBuffer || scratchBuffer.byteLength < needed) {
      scratchBuffer = new Uint8Array(needed);
    }
    buffer = scratchBuffer;
  } else {
    buffer = new Uint8Array(needed);
  }
  try {
    if (borrowed) scratchInUse = true;
    for (let start = 0; start < text.length;) {
      const end = chunkEndAt(text, start, units);
      const { written } = encoder.encodeInto(text.slice(start, end), buffer);
      onChunk(buffer.subarray(0, written));
      start = end;
    }
  } finally {
    if (borrowed) scratchInUse = false;
  }
}

/** The chunk end at `start`: `units` later, or one earlier to keep a surrogate pair whole. */
function chunkEndAt(text: string, start: number, units: number): number {
  const end = Math.min(start + units, text.length);
  // A surrogate pair split across chunks would encode as two replacement characters.
  return end < text.length && isHighSurrogate(text.charCodeAt(end - 1)) ? end - 1 : end;
}
