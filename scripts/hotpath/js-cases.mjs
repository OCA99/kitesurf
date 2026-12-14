// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";

// Boa compiles these functions from their source text, and verify reruns them on V8 to check
// Boa's answers. They must stay self-contained: no module binding exists inside Boa.
function compute() {
  const rows = [];
  for (let i = 0; i < 40; i++) rows.push({ id: i, name: "row" + i, score: (i * 7919) % 1009 });
  const totals = new Map();
  for (const { score } of rows) totals.set(score % 16, (totals.get(score % 16) ?? 0) + score);
  const names = rows
    .filter((row) => row.score % 3 === 0)
    .sort((a, b) => b.score - a.score || a.id - b.id)
    .map((row) => row.name)
    .join();
  let hash = 0;
  for (let i = 0; i < names.length; i++) hash = (Math.imul(hash, 31) + names.charCodeAt(i)) | 0;
  for (const total of totals.values()) hash ^= total;
  return hash;
}

function read(doc) {
  const ids = doc.querySelectorAll("h2");
  let sum = 0;
  for (let i = 0; i < ids.length; i++) {
    const rect = doc.getBoundingClientRect(ids[i]);
    sum += rect.y + rect.width + doc.textContent(ids[i]).length;
  }
  return sum;
}

function write(doc, body, text) {
  const ids = doc.querySelectorAll("p > strong");
  for (let i = 0; i < 8; i++) {
    doc.setAttribute(ids[i], "title", text);
    doc.setNodeText(doc.childIdAt(ids[i], 0), text);
  }
  return doc.getBoundingClientRect(body).height;
}

const LABELS = ["Bold run", "Bold run, edited"];
const EXECUTE = `"use strict"; (${compute})()`;
// V8 enters Boa through these getters: page-script's function trampolines are absent here, and
// a global binding would leak into the other cases.
const BINDINGS = `"use strict"; (() => {
  const read = ${read}, write = ${write}, labels = ${JSON.stringify(LABELS)};
  return { doc: null, body: 0, step: 0,
    get read() { return read(this.doc); },
    get write() { return write(this.doc, this.body, labels[this.step++ % 2]); } };
})()`;

/** Registers the Boa workloads; the helpers are the ones cases.mjs builds its own cases with.
 * @returns {void} */
export function registerJsCases({ run, check, laidOut }) {
  function bound() {
    const state = laidOut();
    state.box = core.ks_eval_page(BINDINGS);
    Object.assign(state.box, { doc: state.doc, body: state.body });
    return state;
  }

  const expected = compute();
  run("js.execution", (state) => (state.result = core.ks_eval_page(EXECUTE)), {
    setup: () => ({ result: core.ks_eval_page("null") }), // builds Boa's context untimed
    verify: ({ result }) => check(result === expected, `Boa: ${result}, V8: ${expected}`),
    batch: 4,
  });
  run("js.dom-read", (state) => (state.result = state.box.read), {
    setup: bound,
    verify: ({ doc, result }) => check(result > 0 && result === read(doc), `Boa read ${result}`),
    batch: 16,
  });
  run("js.dom-write", (state) => (state.result = state.box.write), {
    setup: bound,
    verify({ doc, body, box, result }) {
      const text = LABELS[(box.step - 1) % 2];
      check(doc.textContent(doc.querySelector("p > strong")) === text, "Boa write lost");
      check(result > 720 && result === doc.getBoundingClientRect(body).height, "stale height");
    },
    batch: 4,
  });
}
