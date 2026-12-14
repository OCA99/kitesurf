// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

const WORDS = ["kite", "surf", "glyph", "layout", "stylo", "taffy", "parley", "scene", "wasm"];
const ROWS = 300;
const HIGHLIGHT = "background-color: rgb(255, 240, 200)";

function repeat(count, item, separator = "") {
  return Array.from({ length: count }, (_, i) => item(i)).join(separator);
}

function words(seed, count) {
  return repeat(count, (i) => WORDS[(seed * 7 + i * 5) % WORDS.length], " ");
}

function page(css, body) {
  return `<!doctype html><style>body{margin:0;font:14px/18px sans-serif}${css}</style>${body}`;
}

const cascade = page(
  repeat(480, (i) => {
    const [r, k] = [i % 24, Math.floor(i / 24)];
    return (
      `.r${r} .k${k}{color:rgb(${r},${k},0)}` +
      `.dark .r${r}>.k${k}:nth-child(odd){color:rgb(${r},${k},255)}`
    );
  }),
  repeat(ROWS, (i) => {
    const cells = repeat(4, (j) => `<span class="k${(i + j) % 20}">${words(i + j, 1)}</span>`);
    return `<div class="r${i % 24}">${cells}</div>`;
  }),
);

const inheritance = page(
  ".own{color:rgb(9, 9, 9)}",
  `<main>${repeat(
    200,
    (i) =>
      `<article><h3>Note ${i}</h3><p>${words(i, 6)} <em>${words(i + 1, 3)} <b>${words(i + 2, 2)}
      <i>${words(i + 3, 1)}</i></b></em></p><ul><li>${words(i + 4, 4)}</li>
      <li><span class="own">${words(i + 5, 2)}</span></li></ul></article>`,
  )}</main>`,
);

const grid = page(
  "#g{display:grid;width:960px;grid-template-columns:repeat(8,1fr)}" +
    "#g.six{grid-template-columns:repeat(6,1fr)}#g>div{padding:4px}",
  `<div id="g">${repeat(240, (i) => `<div>${words(i, 1 + ((i * 7) % 9))}</div>`)}</div>`,
);

const flex = page(
  "#f{display:flex;flex-wrap:wrap;width:1000px}#f.narrow{width:750px}" +
    "#f>div{flex:1 0 100px;height:20px}",
  `<div id="f">${repeat(300, (i) => `<div>Item ${i}</div>`)}</div>`,
);

const text = page(
  "#t{width:640px;font-size:14px;line-height:1.4}#t.big{font-size:18px}",
  `<div id="t">${repeat(
    40,
    (i) =>
      `<p>${words(i, 30)} <b>${words(i + 1, 3)}</b> <i>${words(i + 2, 4)}</i>
      <code>${words(i, 1)}_${i}()</code> ${words(i + 3, 24)}</p>`,
  )}</div>`,
);

function record(doc, y = 0) {
  return doc.renderScene(0, y, 0, 0, false, false);
}

/** Registers the style, layout and paint cases that toggle a document between two states.
 * @returns {void} */
export function registerLayoutCases({ run, create, check, laidOut }) {
  function fresh(html, selectors) {
    const state = { doc: create(html), calls: 0 };
    state.doc.resolveLayout();
    for (const [key, selector] of Object.entries(selectors)) {
      state[key] = state.doc.querySelector(selector);
      check(state[key] > 0, `missing ${selector}`);
    }
    return state;
  }

  function sameFrame(scene, y, edit = () => {}) {
    const { doc } = laidOut();
    edit(doc);
    const expected = record(doc, y);
    doc.free();
    return expected.length === scene.length && expected.every((byte, i) => byte === scene[i]);
  }

  run(
    "style.cascade",
    (state) => {
      const { doc, body, target } = state;
      doc.setAttribute(body, "class", state.calls++ % 2 ? "" : "dark");
      return doc.computedStyleValue(target, "color");
    },
    {
      setup: () => fresh(cascade, { body: "body", target: "div:last-child > span:nth-child(3)" }),
      verify({ doc, target, calls }) {
        const expected = `rgb(${(ROWS - 1) % 24}, ${(ROWS - 1 + 2) % 20}, ${calls % 2 ? 255 : 0})`;
        check(doc.computedStyleValue(target, "color") === expected, "wrong cascade winner");
        doc.resolveLayout(); // style reads leave layout dirty
      },
      batch: 4,
    },
  );
  run(
    "style.inheritance",
    (state) => {
      const { doc, main, leaf } = state;
      doc.setAttribute(main, "style", state.calls++ % 2 ? "" : "color: rgb(200, 30, 30)");
      return doc.computedStyleValue(leaf, "color");
    },
    {
      setup: () =>
        fresh(inheritance, {
          main: "main",
          leaf: "article:last-child i",
          own: "article:last-child .own",
        }),
      verify({ doc, leaf, own, calls }) {
        const color = calls % 2 ? "rgb(200, 30, 30)" : "rgb(0, 0, 0)";
        check(doc.computedStyleValue(leaf, "color") === color, "color not inherited");
        check(doc.computedStyleValue(own, "color") === "rgb(9, 9, 9)", "own color overridden");
        doc.resolveLayout(); // style reads leave layout dirty
      },
      batch: 8,
    },
  );
  run(
    "layout.grid",
    (state) => {
      const { doc, grid, last } = state;
      doc.setAttribute(grid, "class", state.calls++ % 2 ? "" : "six");
      return doc.getBoundingClientRect(last);
    },
    {
      setup: () => fresh(grid, { grid: "#g", last: "#g > div:last-child" }),
      verify({ doc, grid, last, calls }) {
        const box = doc.getBoundingClientRect(grid);
        const { x, y, width, height } = doc.getBoundingClientRect(last);
        const six = calls % 2 === 1;
        check(x === (six ? 800 : 840) && width === (six ? 160 : 120), "wrong grid column");
        check(y + height === box.y + box.height, "last row does not end the grid");
      },
      batch: 8,
    },
  );
  run(
    "layout.flex",
    (state) => {
      const { doc, flex, last } = state;
      doc.setAttribute(flex, "class", state.calls++ % 2 ? "" : "narrow");
      return doc.getBoundingClientRect(last);
    },
    {
      setup: () => fresh(flex, { flex: "#f", last: "#f > div:last-child" }),
      verify({ doc, last, calls }) {
        const { y, width } = doc.getBoundingClientRect(last);
        const narrow = calls % 2 === 1;
        check(width === (narrow ? 125 : 100) && y === (narrow ? 840 : 580), "wrong flex line");
      },
      batch: 8,
    },
  );
  run(
    "layout.text",
    (state) => {
      const { doc, text } = state;
      doc.setAttribute(text, "class", state.calls++ % 2 ? "" : "big");
      return doc.getBoundingClientRect(text).height;
    },
    {
      setup: () => fresh(text, { text: "#t" }),
      verify({ doc, text, calls }) {
        const big = calls % 2 === 1;
        const height = doc.getBoundingClientRect(text).height;
        doc.setAttribute(text, "class", big ? "" : "big");
        const other = doc.getBoundingClientRect(text).height;
        check(big ? height > other : height < other, "font size did not reflow the text");
      },
      batch: 4,
    },
  );
  run(
    "paint.scroll",
    (state) => {
      const y = state.calls++ % 2 ? 0 : 1440;
      state.doc.setPageScroll(0, y);
      return (state.scene = record(state.doc, y));
    },
    {
      setup: laidOut,
      verify({ scene, calls }) {
        check(sameFrame(scene, calls % 2 ? 1440 : 0), "scrolled frame differs from a fresh one");
      },
      batch: 32,
    },
  );
  run(
    "paint.dirty",
    (state) => {
      const { doc, p } = state;
      doc.setAttribute(p, "style", state.calls++ % 2 ? "" : HIGHLIGHT);
      return (state.scene = record(doc));
    },
    {
      setup() {
        const state = laidOut();
        state.p = state.doc.querySelector("p");
        state.doc.takeDamageSummary(); // drop the initial layout's damage
        return state;
      },
      verify({ doc, p, scene, calls }) {
        const damage = JSON.parse(doc.takeDamageSummary());
        check(damage.layout.length === 0 && damage.paint.includes(p), "not a paint-only change");
        const style = calls % 2 ? HIGHLIGHT : "";
        const edit = (ref) => ref.setAttribute(ref.querySelector("p"), "style", style);
        check(sameFrame(scene, 0, edit), "repainted frame differs from a fresh one");
      },
      batch: 32,
    },
  );
}
