// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Encodes a string to UTF-8 a bounded chunk at a time, for streaming it into wasm.

const encoder = new TextEncoder();

const isHighSurrogate = (unit: number) => unit >= 0xd800 && unit <= 0xdbff;
const isUtf8Continuation = (byte: number) => (byte & 0xc0) === 0x80;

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

/**
 * Calls `onChunk` with zero-copy `Uint8Array` views of `bytes`, up to `chunkBytes` at a time,
 * never splitting a valid multi-byte UTF-8 sequence across chunks.
 */
export function forEachUtf8ByteChunk(
  bytes: Uint8Array,
  chunkBytes: number,
  onChunk: (chunk: Uint8Array) => void,
): void {
  if (bytes.byteLength === 0) return;
  // At least 4 bytes so backing up past a 4-byte UTF-8 sequence always advances past `start`.
  const step = Math.max(4, Math.floor(chunkBytes));
  for (let start = 0; start < bytes.byteLength;) {
    const end = byteChunkEndAt(bytes, start, step);
    onChunk(bytes.subarray(start, end));
    start = end;
  }
}

/**
 * Strips up to two leading UTF-8 BOMs so raw UTF-8 bytes match `decodeHtmlBytes`, which strips a
 * leading UTF-8 BOM before `TextDecoder("utf-8")` strips at most one additional BOM.
 */
export function stripDecodedUtf8Boms(bytes: Uint8Array): Uint8Array {
  let offset = 0;
  for (let boms = 0; boms < 2; boms += 1) {
    if (
      bytes.byteLength - offset >= 3 &&
      bytes[offset] === 0xef &&
      bytes[offset + 1] === 0xbb &&
      bytes[offset + 2] === 0xbf
    ) {
      offset += 3;
    } else {
      break;
    }
  }
  return offset > 0 ? bytes.subarray(offset) : bytes;
}

/** The chunk end at `start`: `units` later, or one earlier to keep a surrogate pair whole. */
function chunkEndAt(text: string, start: number, units: number): number {
  const end = Math.min(start + units, text.length);
  // A surrogate pair split across chunks would encode as two replacement characters.
  return end < text.length && isHighSurrogate(text.charCodeAt(end - 1)) ? end - 1 : end;
}

function byteChunkEndAt(bytes: Uint8Array, start: number, step: number): number {
  const rawEnd = Math.min(start + step, bytes.byteLength);
  if (rawEnd >= bytes.byteLength) return rawEnd;
  let end = rawEnd;
  // A valid UTF-8 sequence has at most 3 continuation bytes after its lead byte.
  for (let backed = 0; backed < 3 && end > start; backed += 1) {
    const byte = bytes[end];
    if (byte === undefined || !isUtf8Continuation(byte)) break;
    end -= 1;
  }
  const boundary = bytes[end];
  // If `bytes[end]` is still a continuation byte, `bytes[rawEnd]` is an orphan; cut at `rawEnd`.
  return end > start && boundary !== undefined && !isUtf8Continuation(boundary) ? end : rawEnd;
}
