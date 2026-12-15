// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import * as core from "./core.js";
import wasm from "./core.wasm";
import { boaCases } from "./boa-cases.mjs";

function verify(c, value) {
  if (value !== c.expected) throw new Error(`${c.name}: expected ${c.expected}, got ${value}`);
}

function registerCounts(b, c) {
  b.run(
    c.name,
    () => {
      const { result, ...counts } = JSON.parse(core.ks_boa_counts(c.source));
      verify(c, result);
      console.error("BOA_COUNTS:" + JSON.stringify([c.name, counts]));
    },
    { batch: 1, samples: 1, warmup: 0 },
  );
}

function registerPhases(b, c) {
  // Script::codeblock caches its result. Reusing a setup would measure a cache hit
  // or run a second evaluation in a realm with the first one's declarations.
  function phase(name, prepare, measure, check) {
    b.run(c.name + "." + name, measure, {
      batch: 1,
      samples: 30,
      warmup: 0,
      setup() {
        const state = new core.BoaPhase(c.source);
        prepare(state);
        return state;
      },
      teardown(state) {
        try {
          check?.(state);
        } finally {
          state.free();
        }
      },
    });
  }

  const context = (s) => s.context();
  const parse = (s) => {
    context(s);
    s.parse();
  };
  const compile = (s) => {
    parse(s);
    s.compile();
  };
  const execute = (s) => {
    s.execute();
    verify(c, s.result());
  };

  phase("context", () => {}, context);
  phase("lex", context, (s) => b.blackBox(s.lex()));
  phase(
    "syntax",
    context,
    (s) => s.syntax(),
    (s) => s.scope(),
  );
  phase(
    "scope",
    (s) => {
      context(s);
      s.syntax();
    },
    (s) => s.scope(),
  );
  phase("parse", context, (s) => s.parse());
  phase("compile", parse, (s) => s.compile(), execute);
  phase(
    "pack",
    (s) => {
      compile(s);
      s.prepare_pack();
    },
    (s) => b.blackBox(s.pack()),
  );
  phase(
    "execute",
    compile,
    (s) => s.execute(),
    (s) => verify(c, s.result()),
  );

  b.run(c.name + ".gc", () => core.ks_boa_collect(), {
    batch: 1,
    samples: 30,
    warmup: 0,
    setup() {
      verify(c, core.ks_eval_sync(c.source));
    },
  });
  b.run(c.name + ".fresh", () => verify(c, core.ks_eval_sync(c.source)));
  // The class declarations of boa.compile cannot be redeclared in a shared realm.
  // The other sources are self-contained functions and may run on the same page.
  if (c.name !== "boa.compile") {
    b.run(c.name + ".page", () => verify(c, String(core.ks_eval_page(c.source))));
  }
}

export default {
  /** @param {{MODE: string}} env
   * @returns {void} */
  bench(b, env) {
    globalThis.__ks_state = { fetchResource() {}, cancelResource() {}, consoleLog() {} };
    core.initSync({ module: wasm });
    const register = env.MODE === "counters" ? registerCounts : registerPhases;
    for (const c of boaCases) register(b, c);
  },
};
