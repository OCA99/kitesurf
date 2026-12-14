// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";
import wasm from "./core.wasm";
import article from "./article.html";
import sans from "./sans";
import italic from "./italic";
import serif from "./serif";
import mono from "./mono";

function check(ok, message) {
  if (!ok) throw new Error(message);
}

function create() {
  return new core.DomHandle(article, "https://example.test/");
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

function drain() {
  return JSON.parse(core.ks_swap_alloc_stats()).hotpath;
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
    check(Boolean(drain()) === profile, "wrong Wasm variant");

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

    function run(name, fn, setup = laidOut, batch = 1) {
      const timing = name === "layout.initial" ? { batch: 1, warmup: 0 } : {};
      b.run(name, fn, {
        ...(profile ? { batch, warmup: 0, samples: 10 } : timing),
        setup() {
          const state = setup();
          if (profile) drain();
          return state;
        },
        teardown(state) {
          if (profile) console.error("HOTPATH:" + JSON.stringify([name, drain()]));
          if (!state) return;
          const { doc, body, calls } = state;
          try {
            check(doc.layoutClean() && !doc.isPoisoned(), "invalid layout");
            if (calls)
              check(
                doc.getBoundingClientRect(body).width === (calls % 2 ? 640 : 800),
                "stale width",
              );
          } finally {
            doc.free();
          }
        },
      });
    }

    run(
      "dom.parse",
      () => {
        const doc = create();
        b.blackBox(doc.nodeCount());
        doc.free();
      },
      () => null,
    );
    run(
      "layout.initial",
      ({ doc }) => doc.resolveLayout(),
      () => ({ doc: create() }),
    );
    run("dom.query", ({ doc }) => b.blackBox(doc.querySelector("#s40")), laidOut, 64);
    run("dom.query-all", ({ doc }) => b.blackBox(doc.querySelectorAll("p > strong")), laidOut, 64);
    run(
      "layout.read",
      ({ doc, body }) => b.blackBox(doc.getBoundingClientRect(body).width),
      laidOut,
      128,
    );
    run("layout.reflow", (state) => b.blackBox(reflow(state)), laidOut, 4);
    run("paint.record", ({ doc }) => b.blackBox(record(doc)), laidOut, 4);
  },
};
