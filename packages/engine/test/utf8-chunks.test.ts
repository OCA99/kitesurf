// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { decodeHtmlBytes } from "@kitesurf/dom-shim/html-encoding";
import {
  navigateSourceFromScan,
  navigateSourceOf,
  releaseNavigateSource,
} from "@kitesurf/page-script/source-scan";
import { describe, expect, it } from "vitest";
import { forEachUtf8ByteChunk, forEachUtf8Chunk } from "../src/utf8-chunks.ts";

const chunksOfText = (text: string, maxUnits: number) => {
  const chunks: Uint8Array[] = [];
  forEachUtf8Chunk(text, maxUnits, (bytes) => chunks.push(bytes.slice()));
  return chunks;
};

const chunksOfBytes = (bytes: Uint8Array, maxBytes: number) => {
  const chunks: Uint8Array[] = [];
  forEachUtf8ByteChunk(bytes, maxBytes, (chunk) => chunks.push(chunk));
  return chunks;
};

const joinedChunks = (chunks: Uint8Array[]) => {
  const joined = new Uint8Array(chunks.reduce((total, chunk) => total + chunk.byteLength, 0));
  let offset = 0;
  for (const chunk of chunks) {
    joined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return joined;
};

describe("forEachUtf8Chunk", () => {
  // Chunk boundaries land inside pairs; a lone surrogate still becomes U+FFFD as in encode().
  const text = "a\u{1f600}é\u{1f600}\u{1f600}b\ud800c𝔽\udc00".repeat(3);

  it("joins to TextEncoder.encode at every chunk size", () => {
    const whole = new TextEncoder().encode(text);

    for (const maxUnits of [1, 2, 3, 4, 5, 7, 64]) {
      expect(joinedChunks(chunksOfText(text, maxUnits)), `chunks of ${maxUnits} units`).toEqual(
        whole,
      );
    }
  });

  it("never splits a character", () => {
    const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

    for (const chunk of chunksOfText(text, 3)) expect(() => decoder.decode(chunk)).not.toThrow();
  });

  it("calls nothing for an empty string", () => {
    expect(chunksOfText("", 4)).toEqual([]);
  });

  it("handles reentrant calls without corrupting the outer chunk buffer", () => {
    const outer: Uint8Array[] = [];
    const expectedInner = new TextEncoder().encode("INNER-PAYLOAD");
    forEachUtf8Chunk("hello world", 4, (bytes) => {
      const before = bytes.slice();
      const inner: Uint8Array[] = [];
      forEachUtf8Chunk("INNER-PAYLOAD", 5, (innerBytes) => inner.push(innerBytes.slice()));
      // Reentrant call must not overwrite the borrowed scratch buffer before outer reads it.
      expect(bytes).toEqual(before);
      expect(joinedChunks(inner)).toEqual(expectedInner);
      outer.push(bytes.slice());
    });
    expect(joinedChunks(outer)).toEqual(new TextEncoder().encode("hello world"));
  });
});

describe("forEachUtf8ByteChunk", () => {
  const sample = new TextEncoder().encode("a\u{1f600}é中\u{1f600}\u{1f600}b𝔽z".repeat(4));

  it("joins identically to the input at every chunk size", () => {
    for (const maxBytes of [1, 3, 4, 5, 6, 7, 13, 64]) {
      expect(joinedChunks(chunksOfBytes(sample, maxBytes)), `chunks of ${maxBytes} bytes`).toEqual(
        sample,
      );
    }
  });

  it("never splits a valid multi-byte UTF-8 sequence across chunks", () => {
    const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
    for (const maxBytes of [4, 5, 6, 7]) {
      for (const chunk of chunksOfBytes(sample, maxBytes)) {
        expect(() => decoder.decode(chunk)).not.toThrow();
      }
    }
  });

  it("preserves lossy decoding across malformed continuation runs and truncated leads", () => {
    const malformed = new Uint8Array([
      0x61,
      0x80,
      0x80,
      0x80,
      0x80,
      0x80, // 5 orphan continuation bytes
      0xe2,
      0x80,
      0x41, // truncated 3-byte sequence followed by ASCII
      0xf0,
      0x9f,
      0x98,
      0x80,
      0x80, // valid 4-byte emoji + orphan continuation
      0xed,
      0xa0,
      0x80, // UTF-8 encoded lone surrogate
      0xc2,
      0xa9,
      0xff,
      0x62, // valid 2-byte + invalid 0xFF + ASCII
    ]);
    const decoder = new TextDecoder("utf-8", { fatal: false, ignoreBOM: true });
    const whole = decoder.decode(malformed);
    for (const maxBytes of [4, 5, 6, 7, 8]) {
      const chunks = chunksOfBytes(malformed, maxBytes);
      expect(joinedChunks(chunks)).toEqual(malformed);
      const decodedPerChunk = chunks.map((c) => decoder.decode(c)).join("");
      expect(decodedPerChunk, `lossy decode at ${maxBytes}B`).toEqual(whole);
    }
  });

  it("calls nothing for empty bytes", () => {
    expect(chunksOfBytes(new Uint8Array(), 16)).toEqual([]);
  });
});

describe("decodeHtmlBytes UTF-8 BOM bytes", () => {
  const bom = [0xef, 0xbb, 0xbf];
  const body = [...new TextEncoder().encode("<a>")];

  it("returns raw bytes after stripping 0, 1, or 2 leading UTF-8 BOMs and keeps a third", () => {
    const cases: Array<[number, number[], string]> = [
      [0, body, "<a>"],
      [1, body, "<a>"],
      [2, body, "<a>"],
      [3, [...bom, ...body], "\uFEFF<a>"],
    ];
    for (const [count, expectedBytes, expectedHtml] of cases) {
      const input = new Uint8Array([...Array.from({ length: count }, () => bom).flat(), ...body]);
      const decoded = decodeHtmlBytes(input, "text/html");
      expect(decoded.charset, `${count} BOMs`).toBe("utf-8");
      expect(decoded.html, `${count} BOMs`).toBe(expectedHtml);
      expect(decoded.utf8Bytes, `${count} BOMs`).toEqual(new Uint8Array(expectedBytes));
      if (!decoded.utf8Bytes) throw new Error("expected utf8Bytes for UTF-8");
      expect(
        new TextDecoder("utf-8", { fatal: false, ignoreBOM: true }).decode(decoded.utf8Bytes),
        `${count} BOMs`,
      ).toBe(decoded.html);
    }
  });
});

describe("navigateSourceFromScan", () => {
  const html = '<!DOCTYPE html><p onclick="x()">\u4e2d</p>';
  const fonts = {
    outline: true,
    outlineNonLatin: false,
    symbols: true,
    symbols2: false,
    math: false,
    emoji: true,
    cjk: true,
    cjkRegions: ["JP"],
    mono: false,
    serif: true,
    scripts: ["Latn", "Hang"],
    namedRefs: false,
  };
  const scan = {
    fonts,
    eventHandlerAttributes: true,
    doctype: {
      markup: "<!DOCTYPE html>",
      utf8End: 15,
      name: "html",
      publicId: "",
      systemId: "",
    },
  };

  it("wraps Uint8Array bytes by reference with the supplied scan", () => {
    const bytes = new TextEncoder().encode(html);
    const source = navigateSourceFromScan(bytes, scan);

    // The engine already encoded the document, so the view must not be copied or re-encoded.
    expect(source.utf8).toBe(bytes);
    expect(source.fonts).toBe(fonts);
    expect(source.doctype).toBe(scan.doctype);
    expect(source.eventHandlerAttributes).toBe(true);
  });

  it("encodes a string with the supplied scan", () => {
    const encoded = new TextEncoder().encode(html);
    expect(navigateSourceFromScan(html, scan).utf8).toEqual(encoded);
  });

  it("scans raw strings for fonts, event handlers, and doctypes", () => {
    const source = navigateSourceOf(html);
    expect(source.fonts.cjk).toBe(true);
    expect(source.eventHandlerAttributes).toBe(true);
    expect(source.doctype).toEqual({
      markup: "<!DOCTYPE html>",
      utf8End: 15,
      name: "html",
      publicId: "",
      systemId: "",
    });
  });

  it("releases a stripped BOM subarray without detaching its shared buffer", () => {
    const bom = [0xef, 0xbb, 0xbf];
    const withBom = new Uint8Array([...bom, ...new TextEncoder().encode(html)]);
    const shared = withBom.buffer;
    const decoded = decodeHtmlBytes(withBom, "text/html");
    const stripped = decoded.utf8Bytes;
    if (!stripped) throw new Error("expected utf8Bytes for UTF-8");
    expect(stripped.byteOffset).toBe(3);
    expect(stripped.byteLength).toBeLessThan(shared.byteLength);

    const source = navigateSourceFromScan(stripped, scan);
    expect(source.utf8).toBe(stripped);
    releaseNavigateSource(source);

    // The view shares a larger buffer that other code may still read.
    expect(shared.detached).toBe(false);
    expect(withBom.slice(0, bom.length)).toEqual(new Uint8Array(bom));
    expect(source.utf8).toEqual(new TextEncoder().encode(html));

    // Negative control: a view that owns its whole buffer is detached.
    const owned = new TextEncoder().encode(html);
    const ownedBuffer = owned.buffer;
    releaseNavigateSource(navigateSourceFromScan(owned, scan));
    expect(ownedBuffer).toBeInstanceOf(ArrayBuffer);
    expect(ownedBuffer instanceof ArrayBuffer && ownedBuffer.detached).toBe(true);
    expect(owned.byteLength).toBe(0);
  });
});
