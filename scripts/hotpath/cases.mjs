// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";
import { registerBoaCases } from "./boa-cases.mjs";
import { registerBridgeCases } from "./bridge-cases.mjs";
import { registerJsCases } from "./js-cases.mjs";
import { registerLayoutCases } from "./layout-cases.mjs";
import { registerStringCases } from "./string-cases.mjs";
import wasm from "./core.wasm";
import article from "./article.html";
import sans from "./sans";
import italic from "./italic";
import serif from "./serif";
import mono from "./mono";

const SCAN_CHUNK_BYTES = 64 * 1024;
const articleBytes = new TextEncoder().encode(article);

function check(ok, message) {
  if (!ok) throw new Error(message);
}

function scanChunkEnd(bytes, start) {
  const rawEnd = Math.min(start + SCAN_CHUNK_BYTES, bytes.byteLength);
  if (rawEnd >= bytes.byteLength) return rawEnd;
  let end = rawEnd;
  for (let backed = 0; backed < 3 && end > start; backed += 1) {
    const byte = bytes[end];
    if (byte === undefined || (byte & 0xc0) !== 0x80) break;
    end -= 1;
  }
  const boundary = bytes[end];
  return end > start && boundary !== undefined && (boundary & 0xc0) !== 0x80 ? end : rawEnd;
}

function create(html = article) {
  return new core.DomHandle(html, "https://example.test/");
}

function laidOut() {
  const doc = create();
  doc.resolveLayout();
  return { doc, body: doc.querySelector("body"), calls: 0 };
}

function reflow(state) {
  const { doc, body } = state;
  doc.setAttribute(body, "style", state.calls++ % 2 === 0 ? "max-width:640px" : "max-width:800px");
  return doc.getBoundingClientRect(body).width;
}

function record(doc) {
  return doc.renderScene(0, 0, 0, 0, false, false);
}

function memory() {
  return JSON.parse(core.ks_swap_alloc_stats());
}

function detach(state) {
  const { doc, body, subtree } = state;
  const clone = doc.deepCloneNode(subtree);
  const attached = doc.appendChildNode(body, clone);
  const removed = doc.removeNode(clone);
  const detached = doc.nodeCount() > state.nodes;
  const dropped = doc.dropNode(clone);
  state.valid &&= attached && removed && detached && dropped;
  return dropped;
}

export default {
  /** @param {{MODE: "plain" | "profile"}} env
   * @returns {void} */
  bench(b, env) {
    core.initSync({ module: wasm });
    const empty = new Uint8Array();
    const faces = [sans, italic, null, null, serif, null, null, null, null, mono];
    check(
      core.register_ua_fonts(...faces.map((f) => (f ? new Uint8Array(f) : empty)), "noto"),
      "fonts",
    );
    const profile = env.MODE === "profile";
    check(Boolean(memory().hotpath) === profile, "wrong Wasm variant");

    // First layout needs a fresh document for every call. Warm it here because workerd
    // can run multiple warm-up calls per setup even when the sample batch size is one.
    for (let i = 0; i < 5; i++) {
      const state = laidOut();
      const { doc, body } = state;
      check(body > 0 && doc.querySelector("#s40") > 0, "article not parsed");
      check(doc.querySelectorAll("p > strong").length === 50, "wrong selector count");
      check(doc.getBoundingClientRect(body).height > 720, "short article");
      check(record(doc).length > 0, "empty scene");
      check(reflow(state) === 640 && reflow(state) === 800, "width did not change");
      doc.free();
    }

    function run(name, fn, { setup = laidOut, verify, batch = 1, timing } = {}) {
      b.run(name, (state) => b.blackBox(fn(state)), {
        ...(profile ? { batch, warmup: 0, samples: 10 } : timing),
        setup() {
          const state = setup();
          if (profile) memory();
          return state;
        },
        teardown(state) {
          try {
            if (profile) console.error("HOTPATH:" + JSON.stringify([name, memory().hotpath]));
            verify?.(state);
            if (state?.doc) {
              check(state.doc.layoutClean() && !state.doc.isPoisoned(), "invalid layout");
            }
          } finally {
            state?.doc?.free();
          }
        },
      });
    }

    run(
      "dom.parse",
      () => {
        const doc = create();
        const count = doc.nodeCount();
        doc.free();
        return count;
      },
      { setup: () => null },
    );
    run("layout.initial", ({ doc }) => doc.resolveLayout(), {
      setup: () => ({ doc: create() }),
      timing: { batch: 1, warmup: 0 },
    });
    run(
      "dom.scan",
      () => {
        const scanner = new core.DocScanner();
        for (let start = 0; start < articleBytes.length;) {
          const end = scanChunkEnd(articleBytes, start);
          scanner.push(articleBytes.subarray(start, end));
          start = end;
        }
        return scanner.finish().length;
      },
      { setup: () => null, batch: 1 },
    );
    run("dom.query", ({ doc }) => doc.querySelector("#s40"), { batch: 64 });
    run("dom.query-all", ({ doc }) => doc.querySelectorAll("p > strong"), { batch: 64 });
    run("layout.read", ({ doc, body }) => doc.getBoundingClientRect(body).width, { batch: 128 });
    run("layout.reflow", reflow, {
      batch: 4,
      verify({ doc, body, calls }) {
        check(doc.getBoundingClientRect(body).width === (calls % 2 ? 640 : 800), "stale width");
      },
    });
    run("paint.record", ({ doc }) => record(doc), { batch: 4 });

    // Fix the number of cycles per sample so retained bytes have the same meaning
    // across revisions. Prime the reusable node storage before reading the baseline.
    const cycles = 32;
    run("memory.detached", detach, {
      timing: { batch: cycles, warmup: 0 },
      batch: cycles,
      setup() {
        const doc = create("<!doctype html><section>" + "<p>item</p>".repeat(32) + "</section>");
        const body = doc.querySelector("body");
        const subtree = doc.querySelector("section");
        const state = { doc, body, subtree, nodes: doc.nodeCount(), valid: true };
        detach(state);
        doc.resolveLayout();
        state.before = memory().liveBytes;
        return state;
      },
      verify({ doc, valid, nodes, before }) {
        check(valid && doc.nodeCount() === nodes, "detached subtree not reclaimed");
        doc.resolveLayout();
        if (!profile) console.error("DETACHED_BYTES:" + (memory().liveBytes - before));
      },
    });

    registerLayoutCases({ run, create, check, laidOut });
    registerJsCases({ run, create, check, laidOut });
    registerStringCases({ run, create, check, laidOut });
    registerBridgeCases({ run, check });
    registerBoaCases(b, core, { profile, drain: () => memory().hotpath, check });
  },
};
