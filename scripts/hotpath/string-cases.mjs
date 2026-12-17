// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";

function fill(units, phrase) {
  return phrase.repeat(Math.ceil(units / phrase.length)).slice(0, units);
}

// One text per storage class: ASCII and Latin-1 are one byte a unit in Boa and V8, CJK two.
const TEXTS = {
  ascii: fill(1024, "The quick brown fox jumps over the lazy dog. "),
  latin1: fill(1024, "Crème brûlée, façade, déjà vu, naïve. "),
  cjk: fill(1024, "漢字仮名交じり文の例です。"),
  largeLatin1: fill(100_000, "Crème brûlée, façade, déjà vu, naïve. "),
  largeCjk: fill(100_000, "漢字仮名交じり文の例です。"),
};

// Each getter hands V8 one of Boa's strings, or reads one of V8's strings into Boa through
// `src`, an array so indexed reads do not cross property names back to V8.
const BOX = `"use strict"; (() => {
  const texts = ${JSON.stringify(TEXTS)};
  let seq = 0;
  return { src: null,
    get outAscii() { return texts.ascii; },
    get outLatin1() { return texts.latin1; },
    get outCjk() { return texts.cjk; },
    get outShort() { return "row-" + (seq++); },
    get inAscii() { return this.src[0].length; },
    get inLatin1() { return this.src[1].length; },
    get inCjk() { return this.src[2].length; },
    get inLargeLatin1() { return this.src[3].length; },
    get inLargeCjk() { return this.src[4].length; } };
})()`;

const CHUNK_BYTES = 256 * 1024;
const CHUNKS_BATCH = 4;
const BIG_TEXT = fill(64 * 1024 + 1, "The quick brown fox jumps over the lazy dog. ");
const SMALL_TEXT = BIG_TEXT.slice(0, 1024);

/** Registers string-crossing and chunk-read workloads; the helpers come from cases.mjs.
 * @returns {void} */
export function registerStringCases({ run, create, check, laidOut }) {
  let shared = null;
  function boxed() {
    shared ??= (() => {
      const box = core.ks_eval_page(BOX);
      box.src = [TEXTS.ascii, TEXTS.latin1, TEXTS.cjk, TEXTS.largeLatin1, TEXTS.largeCjk];
      return box;
    })();
    return { box: shared, result: null };
  }

  for (const [name, key, text] of [
    ["js.str-out-ascii", "outAscii", TEXTS.ascii],
    ["js.str-out-latin1", "outLatin1", TEXTS.latin1],
    ["js.str-out-cjk", "outCjk", TEXTS.cjk],
  ]) {
    run(name, (state) => (state.result = state.box[key]), {
      setup: boxed,
      verify: ({ result }) => check(result === text, `${name}: Boa sent a different string`),
      batch: 64,
    });
  }
  run("js.str-out-short", (state) => (state.result = state.box.outShort), {
    setup: boxed,
    verify: ({ result }) =>
      check(typeof result === "string" && result.startsWith("row-"), `bad short string: ${result}`),
    batch: 64,
  });
  for (const [name, key, text, batch] of [
    ["js.str-in-ascii", "inAscii", TEXTS.ascii, 64],
    ["js.str-in-latin1", "inLatin1", TEXTS.latin1, 64],
    ["js.str-in-cjk", "inCjk", TEXTS.cjk, 64],
    ["js.str-in-large-latin1", "inLargeLatin1", TEXTS.largeLatin1, 4],
    ["js.str-in-large-cjk", "inLargeCjk", TEXTS.largeCjk, 4],
  ]) {
    run(name, (state) => (state.result = state.box[key]), {
      setup: boxed,
      verify: ({ result }) => check(result === text.length, `${name}: Boa read ${result}`),
      batch,
    });
  }

  // A text node takes a long ASCII string from JS, as the DOM shim's text and attribute writes do.
  function textNode(text) {
    return () => {
      const state = laidOut();
      state.text = state.doc.childIdAt(state.doc.querySelector("p > strong"), 0);
      state.values = [text, text.toUpperCase()];
      state.calls = 0;
      return state;
    };
  }
  for (const [name, text, batch] of [
    ["dom.set-text-1k", SMALL_TEXT, 64],
    ["dom.set-text-64k", BIG_TEXT, 8],
  ]) {
    run(name, (state) => state.doc.setNodeText(state.text, state.values[state.calls++ % 2]), {
      setup: textNode(text),
      verify({ doc, text: id, values, calls }) {
        check(doc.textContent(id) === values[(calls - 1) % 2], `${name}: text not set`);
        doc.resolveLayout();
      },
      batch,
    });
  }

  run("dom.id-attr", (state) => (state.result = state.doc.idAttribute(state.node)), {
    setup() {
      const state = laidOut();
      state.node = state.doc.querySelector("#s40");
      state.result = null;
      return state;
    },
    verify: ({ result }) => check(result === "s40", `dom.id-attr: got ${result}`),
    batch: 64,
  });
  run("dom.node-info", (state) => (state.result = state.doc.nodeInfo(state.node)), {
    setup() {
      const state = laidOut();
      state.node = state.doc.querySelector("#s40");
      state.result = null;
      return state;
    },
    verify: ({ result }) =>
      check(
        result?.localName === "h2" && result?.attributes?.[1] === "s40",
        "dom.node-info: bad info",
      ),
    batch: 64,
  });
  run("dom.node-identity", (state) => (state.result = state.doc.nodeIdentity(state.node)), {
    setup() {
      const state = laidOut();
      state.node = state.doc.querySelector("#s40");
      state.result = null;
      return state;
    },
    verify: ({ result }) =>
      check(result?.nodeType === 1 && result?.localName === "h2", "dom.node-identity: bad info"),
    batch: 64,
  });
  run("dom.attribute-list", (state) => (state.result = state.doc.attributeList(state.node)), {
    setup() {
      const state = laidOut();
      state.node = state.doc.querySelector("#s40");
      state.result = null;
      return state;
    },
    verify: ({ result }) =>
      check(result?.attributes?.[1] === "s40", "dom.attribute-list: bad attrs"),
    batch: 64,
  });
  run("dom.get-document", (state) => (state.result = state.doc.getDocument(-1, false)), {
    setup() {
      const state = laidOut();
      state.result = null;
      return state;
    },
    verify: ({ result }) =>
      check(
        result?.nodeType === 9 && Array.isArray(result?.children) && result.children.length > 0,
        "dom.get-document: bad document",
      ),
    batch: 4,
  });
  run("dom.computed-style", (state) => (state.result = state.doc.computedStyle(state.body)), {
    setup() {
      const state = laidOut();
      state.result = null;
      return state;
    },
    verify: ({ result }) =>
      check(Array.isArray(result) && result.length > 200, "dom.computed-style: bad props"),
    batch: 8,
  });

  const inlineStyle = "color: red !important; margin: 4px 8px; padding: 2px; display: flex;";
  run(
    "css.parse-inline-style",
    (state) => (state.result = core.ks_parse_inline_style(inlineStyle)),
    {
      setup: () => ({ result: null }),
      verify: ({ result }) =>
        check(
          Array.isArray(result) && result.length >= 4 && result[0].important === true,
          "css.parse-inline-style: bad props",
        ),
      batch: 64,
    },
  );

  const sheetCss = Array.from(
    { length: 100 },
    (_, i) =>
      `.c${i}, #id${i} > span { color: red !important; margin: ${i}px; padding: 4px 8px; display: flex; }`,
  ).join("\n");
  run(
    "css.parse-stylesheet",
    (state) => (state.result = core.ks_parse_stylesheet_structured(sheetCss)),
    {
      setup: () => ({ result: null }),
      verify: ({ result }) =>
        check(
          Array.isArray(result?.rules) && result.rules.length === 100,
          "css.parse-stylesheet: bad sheet",
        ),
      batch: 4,
    },
  );

  // About 1 MiB of markup, serialized and read in the chunk size page-script uses. The document
  // outlives the samples; a reader is single-use, so each call makes its own.
  let big = null;
  const document = () => (big ??= create(("<p>" + SMALL_TEXT + "</p>").repeat(1024)));
  function drain(reader, next) {
    let total = 0;
    for (let chunk = next(); chunk.byteLength > 0; chunk = next()) total += chunk.byteLength;
    check(total > 0 && total === reader.byteLength, `read ${total} of ${reader.byteLength}`);
    reader.free();
    return total;
  }
  run(
    "dom.outer-html-bytes",
    ({ dom }) => {
      const bytes = dom.outerHTMLBytes(0, "", "");
      return drain(bytes, () => bytes.nextChunk(CHUNK_BYTES));
    },
    { setup: () => ({ dom: document() }) },
  );
  run(
    "dom.outer-html-stream",
    ({ dom }) => {
      const stream = dom.outerHTMLStream(0, "", "");
      return drain(stream, () => stream.nextChunk(dom, CHUNK_BYTES));
    },
    { setup: () => ({ dom: document() }) },
  );
  // Only the chunk reads: setup serializes a reader for each call of the batch.
  run(
    "dom.outer-html-chunks",
    (state) => {
      const bytes = state.readers.pop();
      return drain(bytes, () => bytes.nextChunk(CHUNK_BYTES, state.scratch));
    },
    {
      setup() {
        const dom = document();
        return {
          dom,
          scratch: new Uint8Array(CHUNK_BYTES),
          readers: Array.from({ length: CHUNKS_BATCH }, () => dom.outerHTMLBytes(0, "", "")),
        };
      },
      verify: ({ readers }) => readers.forEach((reader) => reader.free()),
      timing: { batch: CHUNKS_BATCH, warmup: 0 },
      batch: CHUNKS_BATCH,
    },
  );
}
