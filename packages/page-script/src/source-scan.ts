// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Whole-source scans a navigation needs before the parse: the fonts it wants, its leading doctype
// and whether it has `on…=` attributes. The engine runs them and sends PageScript UTF-8 bytes, so
// the page isolate never holds the source as a string, which would live until a major GC.

import type {
  NavigateSource,
  SourceFontScan,
  SourceOutlineGroups,
} from "@kitesurf/jsrpc-types/page-script";

// These BMP characters use emoji presentation by default. Most loaded fonts do not contain them.
// U+FE0F requests emoji presentation for other characters. Keep the escapes for classRanges.
export const EMOJI_BMP_SCAN =
  /[\u231A-\u231B\u23E9-\u23EC\u23F0\u23F3\u25FD-\u25FE\u2614-\u2615\u2648-\u2653\u267F\u2693\u26A1\u26AA-\u26AB\u26BD-\u26BE\u26C4-\u26C5\u26CE\u26D4\u26EA\u26F2-\u26F3\u26F5\u26FA\u26FD\u2705\u270A-\u270B\u2728\u274C\u274E\u2753-\u2755\u2757\u2795-\u2797\u27B0\u27BF\u2B1B-\u2B1C\u2B50\u2B55\uFE0F]/;

const EMOJI_SCAN = new RegExp(`${EMOJI_BMP_SCAN.source}|[\\u{1F000}-\\u{1FFFF}]`, "u");

const NON_ASCII_RUN = /[^\x00-\x7F]+/g;
const DISTINCT_SET_CAP = 256;
const DISTINCT_BITSET_BYTES = 0x110000 >> 3;
const CODEPOINT_CHUNK_SIZE = 4096;

// Bounded distinct non-ASCII code point collector: uses a small Set on normal pages and promotes
// to a fixed 136 KB bitset above 256 code points, building chunked strings with no cons-rope.
class DistinctCodePoints {
  private small: Set<number> | null = new Set();
  private bits: Uint8Array | null = null;
  private count = 0;

  addRuns(src: string): void {
    if (src.length === 0) return;
    NON_ASCII_RUN.lastIndex = 0;
    for (let match = NON_ASCII_RUN.exec(src); match !== null; match = NON_ASCII_RUN.exec(src)) {
      const run = match[0];
      for (let i = 0; i < run.length;) {
        const cp = run.codePointAt(i) ?? 0;
        this.add(cp);
        i += cp > 0xffff ? 2 : 1;
      }
    }
  }

  private add(cp: number): void {
    const bits = this.bits;
    if (bits) {
      const idx = cp >> 3;
      const mask = 1 << (cp & 7);
      const byte = bits[idx] ?? 0;
      if ((byte & mask) === 0) {
        bits[idx] = byte | mask;
        this.count++;
      }
      return;
    }
    const set = this.small;
    if (!set || set.has(cp)) return;
    if (set.size >= DISTINCT_SET_CAP) {
      const nextBits = new Uint8Array(DISTINCT_BITSET_BYTES);
      for (const prev of set) {
        const prevIdx = prev >> 3;
        nextBits[prevIdx] = (nextBits[prevIdx] ?? 0) | (1 << (prev & 7));
      }
      const idx = cp >> 3;
      nextBits[idx] = (nextBits[idx] ?? 0) | (1 << (cp & 7));
      this.bits = nextBits;
      this.small = null;
      this.count = set.size + 1;
      return;
    }
    set.add(cp);
    this.count++;
  }

  // Pads lone surrogates with spaces so an unpaired high + low surrogate can never combine.
  toString(): string {
    if (this.count === 0) return "";
    const parts: string[] = [];
    const chunk: number[] = [];
    const flush = (): void => {
      if (chunk.length === 0) return;
      parts.push(String.fromCodePoint(...chunk));
      chunk.length = 0;
    };
    const emit = (cp: number): void => {
      if (cp >= 0xd800 && cp <= 0xdfff) {
        flush();
        parts.push(` ${String.fromCharCode(cp)} `);
        return;
      }
      chunk.push(cp);
      if (chunk.length >= CODEPOINT_CHUNK_SIZE) flush();
    };
    if (this.small) {
      for (const cp of this.small) emit(cp);
    } else if (this.bits) {
      const bits = this.bits;
      for (let byteIdx = 0; byteIdx < bits.length; byteIdx++) {
        let b = bits[byteIdx] ?? 0;
        if (b === 0) continue;
        const base = byteIdx << 3;
        for (let bit = 0; b !== 0; bit++, b >>= 1) {
          if (b & 1) emit(base + bit);
        }
      }
    }
    flush();
    return parts.join("");
  }
}

function collectDistinctNonAscii(raw: string, extra = ""): string {
  const seen = new DistinctCodePoints();
  seen.addRuns(raw);
  if (extra.length > 0) seen.addRuns(extra);
  return seen.toString();
}

export const CJK_SCAN =
  /[\u3040-\u30FF\u3400-\u4DBF\u4E00-\u9FFF\uAC00-\uD7AF\uF900-\uFAFF\uFF00-\uFFEF]/;

// Han has regional glyph forms. SC is the default; Japanese and Traditional Chinese text gets its
// own face from a start tag's `lang` (core's rebuild_cjk_fallbacks), and kana alone selects JP.
export const CJK_REGION_SCANS: readonly { region: string; range?: RegExp }[] = [
  { region: "JP", range: /[\u3040-\u30FF\u31F0-\u31FF\uFF66-\uFF9F]/ },
  { region: "TC" },
];

// Matches start-tag `lang` / `xml:lang` attributes for JP/TC. Prose, `data-lang`, and `?lang=` do
// not count; `ja_JP` does. Forward-only `<`/`>` cursors keep tag verification strictly O(n).
const CJK_LANG_ATTR = /\s(?:xml:)?lang\s*=\s*["']?(?:(ja)|zh[-_](?:TW|HK|MO|Hant))(?![a-z0-9])/gi;

function cjkRegionsIn(html: string, nonAscii: string): string[] {
  let wantJp = Boolean(nonAscii.length > 0 && CJK_REGION_SCANS[0]?.range?.test(nonAscii));
  let wantTc = false;
  let nextLt = html.indexOf("<");
  if (nextLt >= 0) {
    let prevLt = -1;
    let cachedLt = -1;
    let cachedGt = -1;
    CJK_LANG_ATTR.lastIndex = nextLt + 1;
    for (let match = CJK_LANG_ATTR.exec(html); match !== null; match = CJK_LANG_ATTR.exec(html)) {
      const isJp = match[1] !== undefined;
      if (isJp ? wantJp : wantTc) continue;
      const idx = match.index;
      while (nextLt >= 0 && nextLt < idx) {
        prevLt = nextLt;
        nextLt = html.indexOf("<", nextLt + 1);
      }
      if (prevLt < 0 || !isAsciiLetter(html.charCodeAt(prevLt + 1))) continue;
      if (cachedLt !== prevLt) {
        cachedLt = prevLt;
        cachedGt = html.indexOf(">", prevLt + 1);
      }
      if (cachedGt >= 0 && cachedGt < idx) continue;
      if (isJp) wantJp = true;
      else wantTc = true;
      if (wantJp && wantTc) break;
    }
  }
  const regions: string[] = [];
  if (wantJp) regions.push("JP");
  if (wantTc) regions.push("TC");
  return regions;
}

function hasListMarkers(html: string): boolean {
  return /<(?:ul|ol|li)[\s/>]/i.test(html);
}

// U+2100-U+2BFF text wants the symbol-tier faces, which cover what the UA faces lack there.
export const SYMBOL_SCAN = /[\u2100-\u2BFF]/;

/** Script faces in registration order, each with the characters that want it. */
export const SCRIPT_RANGES: readonly { tag: string; range: RegExp }[] = [
  // The Latin codepoints a profile's UA faces lack (Latin Extended-D/E, tone letters, 2E43-2E5D
  // punctuation, ff/st ligatures).
  {
    tag: "Latn",
    range:
      /[\u10FB\u1ABF-\u1AC0\u1AC5\u1AC7-\u1ACE\u1DF6-\u1DF9\u2E43-\u2E5D\uA700-\uA716\uA7AF\uA7B8-\uA7CA\uA7D0-\uA7D1\uA7D3\uA7D5-\uA7D9\uA7F2-\uA7F6\uAB66-\uAB6B\uFB00\uFB05-\uFB06]/,
  },
  { tag: "Arab", range: /[\u0600-\u06FF\u0750-\u077F\u08A0-\u08FF\uFB50-\uFDFF\uFE70-\uFEFF]/ },
  { tag: "Hebr", range: /[\u0590-\u05FF\uFB1D-\uFB4F]/ },
  { tag: "Deva", range: /[\u0900-\u097F\uA8E0-\uA8FF]/ },
  { tag: "Thai", range: /[\u0E00-\u0E7F]/ },
  { tag: "Beng", range: /[\u0980-\u09FF]/ },
  { tag: "Taml", range: /[\u0B80-\u0BFF]/ },
  { tag: "Ethi", range: /[\u1200-\u137F\u1380-\u139F\u2D80-\u2DDF]/ },
  { tag: "Guru", range: /[\u0A00-\u0A7F]/ },
  { tag: "Gujr", range: /[\u0A80-\u0AFF]/ },
  { tag: "Knda", range: /[\u0C80-\u0CFF]/ },
  { tag: "Mlym", range: /[\u0D00-\u0D7F]/ },
  { tag: "Telu", range: /[\u0C00-\u0C7F]/ },
  { tag: "Sinh", range: /[\u0D80-\u0DFF]/ },
  { tag: "Mymr", range: /[\u1000-\u109F\uAA60-\uAA7F\uA9E0-\uA9FF]/ },
  { tag: "Khmr", range: /[\u1780-\u17FF\u19E0-\u19FF]/ },
  { tag: "Laoo", range: /[\u0E80-\u0EFF]/ },
  { tag: "Geor", range: /[\u10A0-\u10FF\u2D00-\u2D2F\u1C90-\u1CBF]/ },
  { tag: "Armn", range: /[\u0530-\u058F\uFB13-\uFB17]/ },
  // Noto Sans KR cut to the Hangul blocks; the CJK face has no Hangul syllables.
  { tag: "Hang", range: /[\u1100-\u11FF\u3130-\u318F\uA960-\uA97F\uAC00-\uD7FF\uFFA0-\uFFDC]/ },
];

const ANY_SCRIPT_RANGE = new RegExp(
  "[" +
    SCRIPT_RANGES.map(({ tag, range }) => {
      const source = range.source;
      if (!source.startsWith("[") || !source.endsWith("]")) {
        throw new Error(
          `[kitesurf-fonts] SCRIPT_RANGES[${tag}] must be a bare char class, got ${source}`,
        );
      }
      return source.slice(1, -1);
    }).join("") +
    "]",
);

/** The characters named by numeric character references in `html`, without copying `html`. */
function decodedCharRefsOf(html: string): string {
  if (!html.includes("&#")) return "";
  let decoded = "";
  const refs = /&#(?:x([0-9a-f]+)|([0-9]+));?/gi;
  for (const match of html.matchAll(refs)) {
    const codePoint = Number.parseInt(match[1] ?? match[2] ?? "", match[1] ? 16 : 10);
    if (codePoint > 0 && codePoint <= 0x10ffff && !(codePoint >= 0xd800 && codePoint <= 0xdfff)) {
      decoded += String.fromCodePoint(codePoint);
    }
  }
  return decoded;
}

// Named references for ASCII, Latin-1 letters and everyday punctuation, which the UA faces
// draw. Any other name may stand for symbol text the scan cannot decode without the whole
// entity table, so PageScript probes the parsed text for it instead. `xcirc` is U+25EF.
const PLAIN_NAMED_REF =
  /^(?:amp|lt|gt|quot|apos|nbsp|shy|copy|reg|trade|deg|times|divide|middot|bull|hellip|[mn]dash|[lr][sd]quo|[sb]dquo|[lr]aquo|euro|pound|yen|cent|curren|sect|para|plusmn|micro|iexcl|iquest|ordf|ordm|sup[123]|frac(?:12|14|34)|(?:en|em|thin|hair)sp|zwn?j|lrm|rlm|(?!xcirc)[A-Za-z](?:acute|grave|circ|uml|tilde|ring|cedil|slash)|[AaOo]Elig|szlig|ETH|eth|THORN|thorn)$/;

function hasUncommonNamedRef(html: string): boolean {
  const len = html.length;
  for (let i = html.indexOf("&"); i >= 0; i = html.indexOf("&", i + 1)) {
    if (i + 3 >= len || !isAsciiLetter(html.charCodeAt(i + 1))) continue;
    const limit = Math.min(i + 34, len);
    for (let k = i + 2; k < limit; k++) {
      const ch = html.charCodeAt(k);
      if (ch === 0x3b) {
        if (k > i + 2 && !PLAIN_NAMED_REF.test(html.slice(i + 1, k))) return true;
        break;
      }
      if (!isAsciiLetter(ch) && (ch < 0x30 || ch > 0x39)) break;
    }
  }
  return false;
}

// Codepoints Noto Sans Symbols 2 covers but Noto Sans Symbols does not. Fetching the second
// face only for these keeps its file off pages the first face already serves.
export const SYMBOLS2_EXCLUSIVE =
  /[\u21AF\u21E6-\u21F0\u21F3\u2218-\u2219\u2299\u22C4-\u22C6\u2316\u2318\u231A-\u231B\u2324-\u2328\u232B\u237B\u237D-\u237F\u23CE-\u23CF\u23E9-\u23EA\u23ED-\u23EF\u23F1-\u2426\u2440-\u244A\u25A0-\u25CB\u25CD-\u2609\u260E-\u2612\u2614-\u2623\u2630-\u2637\u263C\u2654-\u2668\u267F-\u268F\u269E-\u26A1\u26AA-\u26AC\u26BD-\u26CD\u26CF-\u26E1\u2700-\u2704\u2706-\u2709\u270B-\u271C\u2722-\u2727\u2729-\u274B\u274D\u274F-\u2753\u2756-\u2775\u2794\u2798-\u27AF\u27B1-\u27BE\u2800-\u28FF\u2981\u29BF\u29EB\u2B00-\u2B0D\u2B12-\u2B2F\u2B4D-\u2B73\u2B76-\u2B95\u2B97-\u2BFD\u2BFF]/;

// Codepoints that Noto Sans Math maps and no face a page always has: the symbol faces, and the
// faces every UA profile registers before layout. Mono, serif, CJK and emoji load on demand, so
// their coverage keeps a codepoint here; core's math_exclusive test recomputes this set.
export const MATH_EXCLUSIVE =
  /[\u219A-\u21AE\u21B0-\u21E5\u21F1-\u21F2\u21F4-\u2211\u2213-\u2217\u221A-\u2298\u229A-\u22C3\u22C7-\u22FF\u2310\u2319\u2320-\u2321\u2336-\u237A\u2395\u239B-\u23AE\u23B0-\u23B9\u23DC-\u23E1\u2500\u2506\u250C\u2510\u2514\u2518\u2550\u2571-\u2572\u2577\u2580\u2584\u2588\u258C\u2590-\u2593\u27C0-\u27FF\u2900-\u2920\u2923-\u2980\u2982-\u29BE\u29C0-\u29EA\u29EC-\u2AFF\u2B0E-\u2B11\u2B30-\u2B4C\u2BFE]/;

const MONO_FACE = /(?:monospace|font-mono|DM(?:%20|\+|\s)+Mono)/i;

export function needsMono(html: string): boolean {
  if (/<(pre|code|kbd|samp|tt|xmp|listing|plaintext)[\s/>]/i.test(html)) return true;
  if (!MONO_FACE.test(html)) return false;
  return hasMonoStyleBlock(html) || hasMonoAttribute(html);
}

// Scanned with indexOf rather than a lazy regex: `<style` with no closing `>` or `</style>`
// made every candidate rescan the rest of the page, and this runs in the engine isolate
// before the navigate RPC.
function hasMonoStyleBlock(html: string): boolean {
  const opens = /<style/gi;
  let scannedTo = -1;
  for (let match = opens.exec(html); match !== null; match = opens.exec(html)) {
    const at = match.index;
    if (isAsciiWordChar(html.charCodeAt(at + "<style".length))) continue;
    if (at < scannedTo) continue;
    const open = html.indexOf(">", at);
    if (open < 0) break;
    const closes = /<\/style>/gi;
    closes.lastIndex = open + 1;
    const close = closes.exec(html);
    if (!close) break;
    scannedTo = close.index + "</style>".length;
    if (MONO_FACE.test(html.slice(open + 1, close.index))) return true;
  }
  return false;
}

function hasMonoAttribute(html: string): boolean {
  for (const [context] of html.matchAll(/(?:class|style)\s*=\s*(?:"[^"]*"|'[^']*')/gi)) {
    if (MONO_FACE.test(context)) return true;
  }
  return false;
}

const SERIF_OTHER =
  /\b(?:cambria|garamond|palatino|baskerville|didot|merriweather|playfair|slabo|roboto\s+slab|constantia|sabon|book\s+antiqua)\b/i;

function needsSerif(html: string): boolean {
  // Check the two most common serif names first (Boyer-Moore literals) before scanning for
  // bare `serif` or the multi-branch family alternation.
  if (/\btimes\b/i.test(html) || /\bgeorgia\b/i.test(html)) return true;
  if (hasSerifOutsideSansSerif(html)) return true;
  return SERIF_OTHER.test(html);
}

const SANS_SERIF_LENGTH = "sans-serif".length;

function isAsciiWordChar(code: number): boolean {
  return (
    (code >= 48 && code <= 57) ||
    (code >= 65 && code <= 90) ||
    (code >= 97 && code <= 122) ||
    code === 95
  );
}

// Same answer as testing /\bserif\b/i after html.replace(/sans-serif/gi, " "), without copying
// the page. Neither token can overlap another, so a `sans-serif` match only matters as the space
// it would leave beside a `serif`.
function hasSerifOutsideSansSerif(html: string): boolean {
  const tokens = /sans-serif|serif/gi;
  const sansSerifAt = /sans-serif/iy;
  let sansSerifEnd = -1;
  for (let match = tokens.exec(html); match !== null; match = tokens.exec(html)) {
    const start = match.index;
    const end = start + match[0].length;
    if (match[0].length === SANS_SERIF_LENGTH) {
      sansSerifEnd = end;
      continue;
    }
    const boundaryBefore =
      start === 0 || start === sansSerifEnd || !isAsciiWordChar(html.charCodeAt(start - 1));
    sansSerifAt.lastIndex = end;
    const boundaryAfter =
      end === html.length || !isAsciiWordChar(html.charCodeAt(end)) || sansSerifAt.test(html);
    if (boundaryBefore && boundaryAfter) return true;
  }
  return false;
}

function isAsciiLetter(code: number): boolean {
  return (code >= 0x41 && code <= 0x5a) || (code >= 0x61 && code <= 0x7a);
}

function isAsciiSpace(code: number): boolean {
  return code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0c || code === 0x0d;
}

function isTagBoundary(code: number): boolean {
  return code === 0x3e || code === 0x2f || isAsciiSpace(code);
}

function matchesTagAt(html: string, pos: number, lowerTag: string): boolean {
  const end = pos + lowerTag.length;
  if (end > html.length || !isTagBoundary(html.charCodeAt(end))) return false;
  for (let i = 0; i < lowerTag.length; i++) {
    if ((html.charCodeAt(pos + i) | 0x20) !== lowerTag.charCodeAt(i)) return false;
  }
  return true;
}

const COMMENT_END = /--!?>/g;

function skipComment(html: string, start: number): number {
  if (html.charCodeAt(start + 4) === 0x3e) return start + 5;
  if (html.startsWith("->", start + 4)) return start + 6;
  COMMENT_END.lastIndex = start + 4;
  const end = COMMENT_END.exec(html);
  return end ? end.index + end[0].length : -1;
}

// HTML5 tag-close scanner (§13.2.5.32-38): finds the closing `>` and whether `/` is a real
// self-closing marker (not part of an unquoted attribute value like `<svg width=100%/>`).
// Encodes self-closing as `-(close + 2)` to avoid per-tag object allocation; `-1` = unclosed.
function scanTagCloseEncoded(html: string, openIdx: number): number {
  const len = html.length;
  // 0 = tag name, 1 = before attr value, 2 = unquoted attr value, 3 = self-closing `/`,
  // 4 = before attr name, 5 = attr name, 6 = after attr name.
  let state = 0;
  for (let i = openIdx + 1; i < len; i++) {
    const ch = html.charCodeAt(i);
    if (ch === 0x3e) return state === 3 ? -(i + 2) : i;
    if (state === 0) {
      if (isAsciiSpace(ch)) state = 4;
      else if (ch === 0x2f && i > openIdx + 1) state = 3;
    } else if (state === 1) {
      if (isAsciiSpace(ch)) continue;
      if (ch === 0x22 || ch === 0x27) {
        const endQuote = html.indexOf(ch === 0x22 ? '"' : "'", i + 1);
        if (endQuote < 0) return -1;
        i = endQuote;
        state = 4;
      } else {
        state = 2;
      }
    } else if (state === 2) {
      if (isAsciiSpace(ch)) state = 4;
    } else if (state === 3 || state === 4) {
      if (isAsciiSpace(ch)) {
        state = 4;
        continue;
      }
      state = ch === 0x2f ? 3 : 5;
    } else if (state === 5) {
      if (ch === 0x3d) state = 1;
      else if (isAsciiSpace(ch)) state = 6;
      else if (ch === 0x2f) state = 3;
    } else {
      if (isAsciiSpace(ch)) continue;
      if (ch === 0x3d) state = 1;
      else state = ch === 0x2f ? 3 : 5;
    }
  }
  return -1;
}

const RAW_CLOSE_SCRIPT = /<\/script(?=[\t\n\f\r />])/gi;
const RAW_CLOSE_STYLE = /<\/style(?=[\t\n\f\r />])/gi;
const RAW_CLOSE_TEXTAREA = /<\/textarea(?=[\t\n\f\r />])/gi;
const RAW_CLOSE_TITLE = /<\/title(?=[\t\n\f\r />])/gi;
const RAW_CLOSE_XMP = /<\/xmp(?=[\t\n\f\r />])/gi;

// Advances past a comment, optional CDATA section, or markup tag at `lt`. Returns the offset
// after the token (or `-(next + 2)` when self-closing), `lt + 1` for plain `<`, or `-1` on EOF.
function advanceMarkupTokenEncoded(html: string, lt: number, allowCdata: boolean): number {
  const ch = html.charCodeAt(lt + 1);
  if (ch === 0x21) {
    if (html.charCodeAt(lt + 2) === 0x2d && html.charCodeAt(lt + 3) === 0x2d) {
      return skipComment(html, lt);
    }
    if (allowCdata && html.startsWith("<![CDATA[", lt)) {
      const end = html.indexOf("]]>", lt + 9);
      return end < 0 ? -1 : end + 3;
    }
    const end = html.indexOf(">", lt + 2);
    return end < 0 ? -1 : end + 1;
  }
  if (ch === 0x3f) {
    const end = html.indexOf(">", lt + 2);
    return end < 0 ? -1 : end + 1;
  }
  if (!isAsciiLetter(ch) && ch !== 0x2f) return lt + 1;
  const encoded = scanTagCloseEncoded(html, lt);
  if (encoded === -1) return -1;
  return encoded < 0 ? encoded - 1 : encoded + 1;
}

function skipRawTextTag(html: string, lt: number, afterOpen: number): number {
  const c1 = html.charCodeAt(lt + 1) | 0x20;
  let closeRe: RegExp | null = null;
  if (c1 === 0x73) {
    if (matchesTagAt(html, lt + 1, "script")) closeRe = RAW_CLOSE_SCRIPT;
    else if (matchesTagAt(html, lt + 1, "style")) closeRe = RAW_CLOSE_STYLE;
  } else if (c1 === 0x74) {
    if (matchesTagAt(html, lt + 1, "textarea")) closeRe = RAW_CLOSE_TEXTAREA;
    else if (matchesTagAt(html, lt + 1, "title")) closeRe = RAW_CLOSE_TITLE;
  } else if (c1 === 0x78 && matchesTagAt(html, lt + 1, "xmp")) {
    closeRe = RAW_CLOSE_XMP;
  }
  if (!closeRe) return afterOpen;
  closeRe.lastIndex = afterOpen;
  const end = closeRe.exec(html);
  if (!end) return -1;
  const encoded = scanTagCloseEncoded(html, end.index);
  if (encoded === -1) return -1;
  const close = encoded < 0 ? -encoded - 2 : encoded;
  return close + 1;
}

const SRCDOC_ATTR = /(?:^|[\t\n\f\r /])srcdoc[\t\n\f\r ]*=[\t\n\f\r ]*(?!""|'')/i;

// Consumes plain text and strictly well-formed non-special tags in C++ Irregexp so
// `hasRealCanvasOrSrcdoc` only invokes the JS HTML5 state machine on comments, raw-text tags,
// canvas/iframe tags, or non-standard/quoted-angle-bracket tags.
const SAFE_HTML_RUN =
  /(?:[^<]+|<(?:\/[a-z][a-z0-9:-]*[\t\n\f\r ]*>|(?!(?:script|style|textarea|title|xmp|canvas|iframe)(?=[\t\n\f\r />]))[a-z][a-z0-9:-]*(?:[\t\n\f\r ]+[a-z0-9_:-]+(?:[\t\n\f\r ]*=[\t\n\f\r ]*(?:"[^"<>]*"|'[^'<>]*'|[^<>\t\n\f\r "'=/]+))?)*[\t\n\f\r ]*\/?>))+/iy;

// Single-pass check for a real `<canvas>` or `<iframe srcdoc=...>` outside quoted attributes,
// comments, and raw-text bodies. Unterminated tokens fail safe to `true`.
function hasRealCanvasOrSrcdoc(html: string, checkCanvas: boolean, checkSrcdoc: boolean): boolean {
  const re =
    checkCanvas && checkSrcdoc
      ? /<(?:canvas|iframe)(?=[\t\n\f\r />])/gi
      : checkCanvas
        ? /<canvas(?=[\t\n\f\r />])/gi
        : /<iframe(?=[\t\n\f\r />])/gi;
  let cursor = 0;
  for (let match = re.exec(html); match !== null; match = re.exec(html)) {
    const pos = match.index;
    if (pos < cursor) continue;
    while (cursor < pos) {
      SAFE_HTML_RUN.lastIndex = cursor;
      if (SAFE_HTML_RUN.exec(html) !== null) {
        cursor = SAFE_HTML_RUN.lastIndex;
        if (cursor >= pos) break;
      }
      const lt = html.indexOf("<", cursor);
      if (lt < 0 || lt >= pos) {
        cursor = pos;
        break;
      }
      const next = advanceMarkupTokenEncoded(html, lt, false);
      if (next === -1) return true;
      cursor = next < 0 ? -next - 2 : next;
      if (!isAsciiLetter(html.charCodeAt(lt + 1))) continue;
      cursor = skipRawTextTag(html, lt, cursor);
      if (cursor < 0) return true;
    }
    if (cursor !== pos) continue;
    const encoded = scanTagCloseEncoded(html, pos);
    if (encoded === -1) return true;
    const close = encoded < 0 ? -encoded - 2 : encoded;
    if ((html.charCodeAt(pos + 1) | 0x20) === 0x63) return true;
    if (SRCDOC_ATTR.test(html.slice(pos + 7, close))) return true;
    cursor = close + 1;
  }
  return false;
}

// Walks only the bytes inside an `<svg>...</svg>` block to find its matching `</svg>`. Returns
// `html.length` for an unclosed `<svg>`, or `-1` to fail safe to full outlines on unterminated
// comments, CDATA, tags, or raw-text blocks inside `<foreignObject>`.
function scanSvgEnd(html: string, openClose: number): number {
  let depth = 1;
  let foreignDepth = 0;
  let i = openClose + 1;
  while (depth > 0) {
    const lt = html.indexOf("<", i);
    if (lt < 0) return html.length;
    const next = html.charCodeAt(lt + 1);
    const encoded = advanceMarkupTokenEncoded(html, lt, true);
    if (encoded === -1) return -1;
    const selfClosing = encoded < 0;
    i = selfClosing ? -encoded - 2 : encoded;
    if (next === 0x2f) {
      if (matchesTagAt(html, lt + 2, "svg")) depth--;
      else if (foreignDepth > 0 && matchesTagAt(html, lt + 2, "foreignobject")) foreignDepth--;
    } else if (isAsciiLetter(next)) {
      if (matchesTagAt(html, lt + 1, "svg") && !selfClosing) {
        depth++;
      } else if (matchesTagAt(html, lt + 1, "foreignobject") && !selfClosing) {
        foreignDepth++;
      } else if (foreignDepth > 0) {
        i = skipRawTextTag(html, lt, i);
        if (i < 0) return -1;
      }
    }
  }
  return i;
}

// Symbol-tier blocks covered strictly by Symbols/Symbols2/Math without CJK or Latn overlap
// (excludes U+2100-U+218F Letterlike/Number Forms and U+2500-U+259F Box Drawing/Block Elements);
// guarded against every lazy face by `outline_groups_cover_every_lazily_fetched_face`.
export const SVG_SCOPED_SYMBOLS = /[\u2190-\u24FF\u25A0-\u2BFF]/;

// A real `<canvas>` element needs full outlines (including non-Latin) for synchronous `fillText`
// readback. Static `<svg><text>` keeps heavy CJK/Hangul/symbol/math faces on `.shaping.otf` unless
// an `<svg>...</svg>` block with `<text>` actually uses those face groups.
function scanOutlineConsumers(
  html: string,
  docHasNonLatin: boolean,
  docCjkRegions: string[],
): { outline: boolean; outlineNonLatin: boolean; outlineGroups?: SourceOutlineGroups } {
  const firstConsumer = /<(?:canvas|svg|iframe)(?=[\t\n\f\r />])/i.exec(html);
  if (!firstConsumer) {
    return { outline: false, outlineNonLatin: false };
  }
  const firstCanvasOrIframeRe = /<(?:canvas|iframe)(?=[\t\n\f\r />])/gi;
  firstCanvasOrIframeRe.lastIndex = firstConsumer.index;
  const firstCanvasOrIframe = firstCanvasOrIframeRe.exec(html);
  if (firstCanvasOrIframe) {
    const startAt = firstCanvasOrIframe.index;
    const isCanvas = (html.charCodeAt(startAt + 1) | 0x20) === 0x63;
    let hasCanvasMention = isCanvas;
    if (!hasCanvasMention) {
      const canvasRe = /<canvas(?=[\t\n\f\r />])/gi;
      canvasRe.lastIndex = startAt + 7;
      hasCanvasMention = canvasRe.test(html);
    }
    let hasIframeMention = !isCanvas;
    if (!hasIframeMention) {
      const iframeRe = /<iframe(?=[\t\n\f\r />])/gi;
      iframeRe.lastIndex = startAt + 7;
      hasIframeMention = iframeRe.test(html);
    }
    const hasSrcdocMention = hasIframeMention && SRCDOC_ATTR.test(html);
    if (
      (hasSrcdocMention || hasCanvasMention) &&
      hasRealCanvasOrSrcdoc(html, hasCanvasMention, hasSrcdocMention)
    ) {
      return { outline: true, outlineNonLatin: true };
    }
  }

  if (!/<text(?=[\t\n\f\r />])/i.test(html)) {
    return { outline: false, outlineNonLatin: false };
  }

  const opens = /<svg(?=[\t\n\f\r />])/gi;
  opens.lastIndex = firstConsumer.index;
  let cursor = 0;
  let hasSvgText = false;
  const svgCodePoints = new DistinctCodePoints();
  for (let match = opens.exec(html); match !== null; match = opens.exec(html)) {
    const pos = match.index;
    if (pos < cursor) continue;
    const encoded = scanTagCloseEncoded(html, pos);
    if (encoded === -1) return { outline: true, outlineNonLatin: true };
    const selfClosing = encoded < 0;
    const close = selfClosing ? -encoded - 2 : encoded;
    if (selfClosing) {
      cursor = close + 1;
      continue;
    }
    const end = scanSvgEnd(html, close);
    if (end < 0) return { outline: true, outlineNonLatin: true };
    cursor = end;
    const block = html.slice(pos, end);
    if (!/<text[\t\n\f\r />]/i.test(block)) continue;
    hasSvgText = true;
    if (!docHasNonLatin) return { outline: true, outlineNonLatin: false };
    if (block.includes("&") && hasUncommonNamedRef(block)) {
      return { outline: true, outlineNonLatin: true };
    }
    svgCodePoints.addRuns(block);
    const decoded = decodedCharRefsOf(block);
    if (decoded.length > 0) svgCodePoints.addRuns(decoded);
  }
  const svgNonLatin = svgCodePoints.toString();
  if (svgNonLatin.length === 0 || !NON_LATIN_SVG.test(svgNonLatin)) {
    return { outline: hasSvgText, outlineNonLatin: false };
  }
  const jpRange = CJK_REGION_SCANS[0]?.range;
  for (let i = 0; i < svgNonLatin.length;) {
    const cp = svgNonLatin.codePointAt(i) ?? 0;
    const ch = String.fromCodePoint(cp);
    i += cp > 0xffff ? 2 : 1;
    if (!NON_LATIN_SVG.test(ch)) continue;
    if (
      !SVG_SCOPED_SYMBOLS.test(ch) &&
      !CJK_SCAN.test(ch) &&
      !(jpRange && jpRange.test(ch)) &&
      !ANY_SCRIPT_RANGE.test(ch) &&
      !EMOJI_BMP_SCAN.test(ch)
    ) {
      return { outline: true, outlineNonLatin: true };
    }
  }
  const cjk = CJK_SCAN.test(svgNonLatin);
  const symbols = SYMBOL_SCAN.test(svgNonLatin);
  const cjkRegions = cjk
    ? docCjkRegions.slice()
    : CJK_REGION_SCANS.filter(({ range }) => range?.test(svgNonLatin)).map(({ region }) => region);
  const outlineGroups: SourceOutlineGroups = {
    symbols,
    symbols2: symbols && SYMBOLS2_EXCLUSIVE.test(svgNonLatin),
    math: symbols && MATH_EXCLUSIVE.test(svgNonLatin),
    cjk,
    cjkRegions,
    scripts: scriptTagsIn(svgNonLatin),
  };
  return { outline: true, outlineNonLatin: true, outlineGroups };
}

// Codepoints outside NotoSans's guaranteed Latin/Greek/Cyrillic, Latin Extended Additional
// (U+1E00-U+1EFF), General Punctuation (U+2000-U+206F), and Currency Symbols (U+20A0-U+20CF);
// guarded against all shipped lazy faces by `non_latin_svg_covers_every_lazily_fetched_face`.
export const NON_LATIN_SVG = /[\u0530-\u1DFF\u1F00-\u1FFF\u2070-\u209F\u20D0-\u{10FFFF}]/u;

/** Script face tags present in `nonAscii`, in registration order. */
function scriptTagsIn(nonAscii: string): string[] {
  if (nonAscii.length === 0 || !ANY_SCRIPT_RANGE.test(nonAscii)) return [];
  const tags: string[] = [];
  for (const { tag, range } of SCRIPT_RANGES) {
    if (range.test(nonAscii)) tags.push(tag);
  }
  return tags;
}

/** The font faces `html` wants before its first layout. */
export function scanSourceFonts(html: string): SourceFontScan {
  // Scan `html` and decoded numeric references into one deduplicated non-ASCII string so all
  // character-class scans run on a few dozen code points instead of rescanning megabytes of ASCII.
  const decoded = decodedCharRefsOf(html);
  const nonAscii = collectDistinctNonAscii(html, decoded);
  const listMarkers = hasListMarkers(html);
  const symbols = listMarkers || (nonAscii.length > 0 && SYMBOL_SCAN.test(nonAscii));
  const namedRefs = hasUncommonNamedRef(html);
  const cjkRegions = cjkRegionsIn(html, nonAscii);
  const docHasNonLatin = namedRefs || (nonAscii.length > 0 && NON_LATIN_SVG.test(nonAscii));
  const outlines = scanOutlineConsumers(html, docHasNonLatin, cjkRegions);

  const scan: SourceFontScan = {
    outline: outlines.outline,
    outlineNonLatin: outlines.outlineNonLatin,
    symbols,
    symbols2:
      symbols && (listMarkers || (nonAscii.length > 0 && SYMBOLS2_EXCLUSIVE.test(nonAscii))),
    math: symbols && nonAscii.length > 0 && MATH_EXCLUSIVE.test(nonAscii),
    emoji: nonAscii.length > 0 && EMOJI_SCAN.test(nonAscii),
    cjk: nonAscii.length > 0 && CJK_SCAN.test(nonAscii),
    cjkRegions,
    mono: needsMono(html),
    serif: needsSerif(html),
    scripts: scriptTagsIn(nonAscii),
    namedRefs,
  };
  if (outlines.outlineGroups) scan.outlineGroups = outlines.outlineGroups;
  return scan;
}

// A comment ends at its first `-->`, and a declaration at its first `?>`. Lazy matches span
// several tokens and backtrack exponentially on repeated empty comments/declarations.
const LEADING_COMMENTS = String.raw`(?:\s|<!--(?:(?!-->)[\s\S])*-->|<\?(?:(?!\?>)[\s\S])*\?>)*`;
const SOURCE_DOCTYPE = new RegExp(String.raw`^(${LEADING_COMMENTS})(<!doctype\b[^>]*>)`, "i");

interface ParsedSourceDoctype {
  markup: string;
  name: string;
  publicId: string;
  systemId: string;
}

/** The leading doctype, normalised, its original-case fields, and the UTF-16 offset past it. */
export function sourceDoctypeOf(
  html: string,
): { markup: string; name: string; publicId: string; systemId: string; end: number } | null {
  const match = html.match(SOURCE_DOCTYPE);
  const raw = match?.[2];
  if (!raw) return null;
  const prefix = match?.[1] ?? "";
  return { ...parseDoctype(raw), end: prefix.length + raw.length };
}

function takeQuotedDoctypeId(text: string): { value: string; rest: string } | null {
  const match = /^\s*("([^"]*)"|'([^']*)')/.exec(text);
  if (!match) return null;
  return { value: match[2] ?? match[3] ?? "", rest: text.slice(match[0].length) };
}

function parseDoctypeFields(body: string): { name: string; publicId: string; systemId: string } {
  const nameMatch = /^([^\s>]+)/.exec(body);
  if (!nameMatch) return { name: "", publicId: "", systemId: "" };
  const name = nameMatch[1] ?? "";
  let rest = body.slice(nameMatch[0].length).trimStart();
  if (rest.length === 0) return { name, publicId: "", systemId: "" };
  const keywordMatch = /^(public|system)(?=[\s"']|$)/i.exec(rest);
  if (!keywordMatch) return { name, publicId: "", systemId: "" };
  const isPublic = (keywordMatch[1] ?? "").toLowerCase() === "public";
  rest = rest.slice(keywordMatch[0].length);
  const first = takeQuotedDoctypeId(rest);
  if (!first) return { name, publicId: "", systemId: "" };
  if (!isPublic) return { name, publicId: "", systemId: first.value };
  const second = takeQuotedDoctypeId(first.rest);
  return { name, publicId: first.value, systemId: second?.value ?? "" };
}

/** The doctype markup normalised to `<!DOCTYPE name ...>`, or `raw` when it does not parse. */
function parseDoctype(raw: string): ParsedSourceDoctype {
  const body = raw.slice("<!doctype".length, -1).trim();
  const fields = parseDoctypeFields(body);
  const parsed = body.match(
    /^([^\s>]+)(?:\s+(PUBLIC|SYSTEM)\s*(?:"([^"]*)"|'([^']*)')(?:\s*(?:"([^"]*)"|'([^']*)'))?)?$/i,
  );
  if (!parsed) return { markup: raw, ...fields };

  const name = parsed[1]?.toLowerCase() ?? "html";
  const keyword = parsed[2]?.toUpperCase();
  const firstId = parsed[3] ?? parsed[4];
  const secondId = parsed[5] ?? parsed[6];
  const quote = (value: string) => (value.includes('"') ? `'${value}'` : `"${value}"`);
  if (keyword === "PUBLIC" && firstId !== undefined) {
    const system = secondId === undefined ? "" : ` ${quote(secondId)}`;
    return { markup: `<!DOCTYPE ${name} PUBLIC ${quote(firstId)}${system}>`, ...fields };
  }
  if (keyword === "SYSTEM" && firstId !== undefined) {
    return { markup: `<!DOCTYPE ${name} SYSTEM ${quote(firstId)}>`, ...fields };
  }
  return { markup: `<!DOCTYPE ${name}>`, ...fields };
}

/** Frees `source`'s bytes now rather than at the next GC. Its scans stay readable. */
export function releaseNavigateSource(source: NavigateSource): void {
  const { buffer, byteLength } = source.utf8;
  // Detach only a buffer the view owns whole; another view may share a larger one.
  if (buffer instanceof ArrayBuffer && !buffer.detached && buffer.byteLength === byteLength) {
    buffer.transfer(0);
  }
}

export type NavigateSourceScan = Omit<NavigateSource, "utf8">;

// Wraps `html` as UTF-8 with a precomputed Rust `DocScanner` scan (no JS HTML rescanning).
// A `Uint8Array` is aliased directly: the caller transfers ownership and
// `releaseNavigateSource` may detach its backing `ArrayBuffer`.
export function navigateSourceFromScan(
  html: string | Uint8Array,
  scan: NavigateSourceScan,
): NavigateSource {
  return {
    utf8: typeof html === "string" ? new TextEncoder().encode(html) : html,
    ...scan,
  };
}

export const MONO_FONT_PATH = "/fonts/NotoSansMono.ttf";
export const SYMBOL_FONT_PATHS = [
  "/fonts/NotoSansSymbols.ttf",
  "/fonts/NotoSansSymbols2.ttf",
] as const;
export const MATH_FONT_PATH = "/fonts/NotoSansMath.ttf";
export const EMOJI_FONT_PATH = "/fonts/noto-color-emoji.woff2";
export const EMOJI_SHAPING_PATH = "/fonts/noto-color-emoji.shaping.otf";
export const CJK_FONT_PATH = "/fonts/NotoSansCJKsc-Regular.woff2";
export const CJK_SHAPING_PATH = "/fonts/NotoSansCJKsc-Regular.shaping.otf";

export const CJK_REGION_FILES: Record<string, string> = {
  JP: "NotoSansCJKjp-Regular",
  TC: "NotoSansCJKtc-Regular",
};

export const SCRIPT_FONT_FILES: Record<string, string> = {
  // Noto Sans for the Latin codepoints a profile's UA faces lack; only when the profile asks.
  Latn: "NotoSans.ttf",
  Arab: "NotoSansArabic.ttf",
  Hebr: "NotoSansHebrew.ttf",
  Deva: "NotoSansDevanagari.ttf",
  Thai: "NotoSansThai.ttf",
  Beng: "NotoSansBengali.ttf",
  Taml: "NotoSansTamil.ttf",
  Ethi: "NotoSansEthiopic.ttf",
  Guru: "NotoSansGurmukhi.ttf",
  Gujr: "NotoSansGujarati.ttf",
  Knda: "NotoSansKannada.ttf",
  Mlym: "NotoSansMalayalam.ttf",
  Telu: "NotoSansTelugu.ttf",
  Sinh: "NotoSansSinhala.ttf",
  Mymr: "NotoSansMyanmar.ttf",
  Khmr: "NotoSansKhmer.ttf",
  Laoo: "NotoSansLao.ttf",
  Geor: "NotoSansGeorgian.ttf",
  Armn: "NotoSansArmenian.ttf",
  Hang: "NotoSansKR.ttf",
};

export function shapingFontPath(path: string): string {
  return path.replace(/\.ttf$/, ".shaping.otf");
}

export interface StartupFontProfile {
  faces: readonly string[];
  serifOnDemand: boolean;
  latinFallback?: boolean;
}

/** Font asset paths PageScript will request during startup, matching `font-loader.ts`. */
export function plannedStartupFontPaths(
  profile: StartupFontProfile,
  scan: SourceFontScan | null,
  html: string | null | undefined,
  pixelFree: boolean,
): string[] {
  const wanted = new Set<string>();
  const wantFullUa = Boolean(!pixelFree && scan?.outline);
  const groups = wantFullUa && scan?.outlineNonLatin ? scan.outlineGroups : undefined;
  const wantFullNonLatin = Boolean(wantFullUa && scan?.outlineNonLatin && !groups);
  const pickTtf = (fullPath: string, full: boolean): string =>
    full ? fullPath : shapingFontPath(fullPath);

  profile.faces.forEach((p, i) => {
    if (!p) return;
    // Core UA faces 4..7 are the serif family (see core/src/resources/fonts.rs UA_FONTS).
    if (profile.serifOnDemand && i >= 4 && i < 7 && !scan?.serif) return;
    wanted.add(pickTtf(p, wantFullUa));
  });
  const wantMono = scan ? scan.mono : typeof html === "string" && needsMono(html);
  if (wantMono) wanted.add(pickTtf(MONO_FONT_PATH, wantFullUa));
  if (!scan) return [...wanted];

  if (scan.symbols) {
    wanted.add(pickTtf(SYMBOL_FONT_PATHS[0], wantFullNonLatin || groups?.symbols === true));
  }
  if (scan.symbols2) {
    wanted.add(pickTtf(SYMBOL_FONT_PATHS[1], wantFullNonLatin || groups?.symbols2 === true));
  }
  if (scan.math) {
    wanted.add(pickTtf(MATH_FONT_PATH, wantFullNonLatin || groups?.math === true));
  }
  if (scan.emoji) wanted.add(EMOJI_SHAPING_PATH);
  if (scan.cjk) {
    wanted.add(wantFullNonLatin || groups?.cjk === true ? CJK_FONT_PATH : CJK_SHAPING_PATH);
  }
  for (const region of scan.cjkRegions) {
    const file = CJK_REGION_FILES[region];
    if (!file) continue;
    const full = wantFullNonLatin || groups?.cjkRegions.includes(region) === true;
    wanted.add(`/fonts/${file}${full ? ".woff2" : ".shaping.otf"}`);
  }
  for (const tag of scan.scripts) {
    if (tag === "Latn" && !profile.latinFallback) continue;
    const file = SCRIPT_FONT_FILES[tag];
    if (!file) continue;
    wanted.add(
      pickTtf(`/fonts/${file}`, wantFullNonLatin || groups?.scripts.includes(tag) === true),
    );
  }
  return [...wanted];
}

/** `html` as UTF-8 with the JS source scans (kept for pure-Node unit tests without wasm). */
export function navigateSourceOf(html: string): NavigateSource {
  const encoder = new TextEncoder();
  const utf8 = encoder.encode(html);
  const doctype = sourceDoctypeOf(html);

  return {
    utf8,
    fonts: scanSourceFonts(html),
    eventHandlerAttributes: /\son\w+\s*=/i.test(html),
    doctype: doctype
      ? {
          markup: doctype.markup,
          utf8End: encoder.encode(html.slice(0, doctype.end)).length,
          name: doctype.name,
          publicId: doctype.publicId,
          systemId: doctype.systemId,
        }
      : null,
  };
}
